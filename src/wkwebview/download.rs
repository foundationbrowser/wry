use std::{cell::RefCell, env::current_dir, path::PathBuf, ptr::null_mut};

use objc2::{rc::Retained, runtime::ProtocolObject, DeclaredClass, Message};
use objc2_foundation::{
  NSData, NSError, NSObjectProtocol, NSProgressReporting, NSString, NSURLResponse, NSURL,
};
use objc2_web_kit::{WKDownload, WKNavigationAction, WKNavigationResponse};

#[cfg(target_os = "ios")]
use crate::wkwebview::ios::WKWebView::WKWebView;
#[cfg(target_os = "macos")]
use objc2_web_kit::WKWebView;

use crate::{next_download_id, DownloadStarted};

use super::class::{
  wry_download_delegate::WryDownloadDelegate, wry_navigation_delegate::WryNavigationDelegate,
};

/// A download that is still running, held so it can be measured and stopped.
///
/// WebKit hands the delegate a `WKDownload` and nothing else to name it by, so the id minted when
/// the destination is decided is kept beside the download itself.
struct Live {
  id: u64,
  download: Retained<WKDownload>,
  url: String,
  destination: PathBuf,
}

thread_local! {
  static LIVE: RefCell<Vec<Live>> = const { RefCell::new(Vec::new()) };
}

fn matches(live: &Live, download: &WKDownload) -> bool {
  std::ptr::eq(Retained::as_ptr(&live.download), download)
}

/// Removes a download from the list and reports what it was, so an ending is reported once.
fn take(download: &WKDownload) -> Option<(u64, String, PathBuf)> {
  LIVE.with_borrow_mut(|live| {
    let at = live.iter().position(|one| matches(one, download))?;
    let one = live.remove(at);
    Some((one.id, one.url, one.destination))
  })
}

pub(crate) fn progress(id: u64) -> Option<(u64, Option<u64>)> {
  LIVE.with_borrow(|live| {
    let one = live.iter().find(|one| one.id == id)?;
    unsafe {
      let progress = one.download.progress();
      let written = progress.completedUnitCount().max(0) as u64;
      let total = progress.totalUnitCount();
      Some((written, (total > 0).then_some(total as u64)))
    }
  })
}

pub(crate) fn cancel(id: u64) -> bool {
  LIVE.with_borrow_mut(|live| {
    let Some(at) = live.iter().position(|one| one.id == id) else {
      return false;
    };
    let one = live.remove(at);
    // The block is what asks WebKit for resume data; nothing here resumes, so nothing is kept.
    unsafe { one.download.cancel(None) };
    true
  })
}

// Download action handler
pub(crate) fn navigation_download_action(
  this: &WryNavigationDelegate,
  _webview: &WKWebView,
  _action: &WKNavigationAction,
  download: &WKDownload,
) {
  unsafe {
    if let Some(delegate) = &this.ivars().download_delegate {
      let proto_delegate = ProtocolObject::from_ref(&**delegate);
      download.setDelegate(Some(proto_delegate));
    }
  }
}

// Download response handler
pub(crate) fn navigation_download_response(
  this: &WryNavigationDelegate,
  _webview: &WKWebView,
  _response: &WKNavigationResponse,
  download: &WKDownload,
) {
  unsafe {
    if let Some(delegate) = &this.ivars().download_delegate {
      let proto_delegate = ProtocolObject::from_ref(&**delegate);
      download.setDelegate(Some(proto_delegate));
    }
  }
}

/// The url this download is for.
///
/// A download that came from a `blob:` or `data:` url has no original request at all, so the
/// response is asked next and an empty string is the last resort — the handler is still owed the
/// call, and a missing url is not a reason to drop a download on the floor.
fn download_url(download: &WKDownload, response: &NSURLResponse) -> String {
  unsafe {
    download
      .originalRequest()
      .and_then(|request| request.URL())
      .or_else(|| response.URL())
      .and_then(|url| url.absoluteString())
      .map(|url| url.to_string())
      .unwrap_or_default()
  }
}

/// Whether a gesture on the page started this.
///
/// `isUserInitiated` arrived after `WKDownload` itself did, so it is asked for rather than assumed.
fn user_initiated(download: &WKDownload) -> bool {
  unsafe {
    if !download.respondsToSelector(objc2::sel!(isUserInitiated)) {
      return true;
    }
    download.isUserInitiated()
  }
}

pub(crate) fn download_policy(
  this: &WryDownloadDelegate,
  download: &WKDownload,
  response: &NSURLResponse,
  suggested_filename: &NSString,
  completion_handler: &block2::Block<dyn Fn(*const NSURL)>,
) {
  unsafe {
    let url = download_url(download, response);
    let suggested_filename = suggested_filename.to_string();
    let mut download_destination =
      dirs::download_dir().unwrap_or_else(|| current_dir().unwrap_or_default());

    download_destination.push(&suggested_filename);

    let (stem, ext) = suggested_filename
      .split_once('.')
      .map(|(base, ext)| (base, format!(".{ext}")))
      .unwrap_or((suggested_filename.as_str(), "".to_string()));

    // WebView2 does not overwrite files but appends numbers
    let mut counter = 1;
    while download_destination.exists() {
      download_destination.set_file_name(format!("{stem} ({counter}){ext}"));
      counter += 1;
    }

    let expected = response.expectedContentLength();
    let started = DownloadStarted {
      id: next_download_id(),
      url: url.clone(),
      suggested_filename,
      mime_type: response.MIMEType().map(|mime| mime.to_string()),
      expected_size: (expected > 0).then_some(expected as u64),
      user_initiated: user_initiated(download),
    };
    let id = started.id;

    let Some(started_fn) = &this.ivars().started else {
      #[cfg(feature = "tracing")]
      tracing::warn!("WebView instance is dropped! This navigation handler shouldn't be called.");
      (*completion_handler).call((null_mut(),));
      return;
    };

    let allowed = started_fn.borrow_mut()(started, &mut download_destination);
    if !allowed {
      (*completion_handler).call((null_mut(),));
      return;
    }

    LIVE.with_borrow_mut(|live| {
      live.push(Live {
        id,
        download: download.retain(),
        url,
        destination: download_destination.clone(),
      })
    });

    let path = NSString::from_str(&download_destination.display().to_string());
    let ns_url = NSURL::fileURLWithPath_isDirectory(&path, false);
    (*completion_handler).call((Retained::as_ptr(&ns_url),));
  }
}

pub(crate) fn download_did_finish(this: &WryDownloadDelegate, download: &WKDownload) {
  let Some((id, url, destination)) = take(download) else {
    return;
  };
  if let Some(completed_fn) = this.ivars().completed.clone() {
    completed_fn(id, url, Some(destination), true);
  }
}

pub(crate) fn download_did_fail(
  this: &WryDownloadDelegate,
  download: &WKDownload,
  error: &NSError,
  _resume_data: &NSData,
) {
  #[cfg(debug_assertions)]
  {
    let description = error.localizedDescription().to_string();
    eprintln!("Download failed with error: {description}");
  }

  let Some((id, url, _)) = take(download) else {
    return;
  };
  if let Some(completed_fn) = this.ivars().completed.clone() {
    completed_fn(id, url, None, false);
  }
}
