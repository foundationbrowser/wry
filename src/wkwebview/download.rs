use std::{
  cell::RefCell,
  env::current_dir,
  path::{Path, PathBuf},
  ptr::{null_mut, NonNull},
};

use objc2::{rc::Retained, runtime::ProtocolObject, DeclaredClass, Message};
use objc2_foundation::{
  NSData, NSError, NSHTTPURLResponse, NSObjectProtocol, NSProgressReporting, NSString,
  NSURLResponse, NSURL,
};
use objc2_web_kit::{WKDownload, WKNavigationAction, WKNavigationResponse};

#[cfg(target_os = "ios")]
use crate::wkwebview::ios::WKWebView::WKWebView;
#[cfg(target_os = "macos")]
use objc2_web_kit::WKWebView;

use crate::{next_download_id, DownloadStarted};

use super::class::{
  wry_download_delegate::WryDownloadDelegate, wry_navigation_delegate::WryNavigationDelegate,
  wry_web_view::WryWebView,
};

/// A download that is still worth something, held so it can be measured, stopped and taken up
/// again.
///
/// WebKit hands the delegate a `WKDownload` and nothing else to name it by, so the id minted when
/// the destination is decided is kept beside the download itself.
///
/// The delegate and the webview are retained here rather than left to the tab, because
/// `WKDownload`'s delegate is a weak reference: a tab that closes releases the only strong one, and
/// a download whose delegate has gone is a transfer nothing is ever told the end of. Holding both
/// for as long as the download is worth something is what lets one outlive the page that asked for
/// it.
struct Live {
  id: u64,
  /// `None` while this is paused, and between a resume being asked for and WebKit handing back the
  /// download it made.
  download: Option<Retained<WKDownload>>,
  delegate: Retained<WryDownloadDelegate>,
  /// What a resume is asked of. Absent only where the tab went before the download did.
  webview: Option<Retained<WryWebView>>,
  url: String,
  destination: PathBuf,
  /// What WebKit handed back when this stopped, and the whole of what taking it up again needs.
  resume: Option<Retained<NSData>>,
  /// A resume has been asked for, and the download it produces has not arrived yet.
  resuming: bool,
}

thread_local! {
  static LIVE: RefCell<Vec<Live>> = const { RefCell::new(Vec::new()) };
  /// Whether the download being offered *right now* could be taken up again if it stopped.
  ///
  /// One slot, because the question is synchronous: WebKit asks where to put a file, the handler
  /// answers, and nothing else is being decided in between. The handler is the only caller and it
  /// is called from inside the question, which is the one moment the response is in hand.
  static OFFERED: RefCell<Option<(u64, bool)>> = const { RefCell::new(None) };
}

fn matches(live: &Live, download: &WKDownload) -> bool {
  live
    .download
    .as_ref()
    .is_some_and(|one| std::ptr::eq(Retained::as_ptr(one), download))
}

/// Removes a download from the list and reports what it was, so an ending is reported once.
///
/// A paused download matches nothing: its `WKDownload` was let go when it stopped, so the ending
/// WebKit may report for it belongs to a transfer somebody already knows about.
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
    let download = one.download.as_ref()?;
    unsafe {
      let progress = download.progress();
      let written = progress.completedUnitCount().max(0) as u64;
      let total = progress.totalUnitCount();
      Some((written, (total > 0).then_some(total as u64)))
    }
  })
}

/// Stops a download for good, and lets go of everything it was holding.
///
/// A paused one has no transfer left to stop, and this is still how it ends: the webview and the
/// delegate it kept so it could be taken up again go with the row.
pub(crate) fn cancel(id: u64) -> bool {
  let Some(one) = remove(id) else {
    return false;
  };
  // The block is what asks WebKit for resume data. Nothing is going to be taken up again, so
  // nothing is kept.
  if let Some(download) = one.download {
    unsafe { download.cancel(None) };
  }
  true
}

fn remove(id: u64) -> Option<Live> {
  LIVE.with_borrow_mut(|live| {
    let at = live.iter().position(|one| one.id == id)?;
    Some(live.remove(at))
  })
}

/// Whether this download could be taken up from where it stopped.
pub(crate) fn resumable(id: u64) -> bool {
  LIVE.with_borrow(|live| {
    live
      .iter()
      .any(|one| one.id == id && one.resume.is_some() && one.webview.is_some())
  })
}

/// Stops the transfer and keeps what is needed to start it again.
///
/// This is `cancel` with the block filled in: the same call, and the difference is only whether
/// anybody kept the answer. The partial file is left exactly where it is, since resume data that
/// names a file nothing wrote is resume data for nothing.
pub(crate) fn pause(id: u64) -> bool {
  let download = LIVE.with_borrow_mut(|live| {
    let one = live.iter_mut().find(|one| one.id == id)?;
    one.resuming = false;
    one.download.take()
  });
  let Some(download) = download else {
    return false;
  };
  let kept = block2::RcBlock::new(move |data: *mut NSData| {
    let data = unsafe { Retained::retain(data) };
    LIVE.with_borrow_mut(|live| {
      if let Some(one) = live.iter_mut().find(|one| one.id == id) {
        one.resume = data;
      }
    });
  });
  unsafe { download.cancel(Some(&kept)) };
  true
}

/// Starts the transfer again from where it stopped.
///
/// WebKit answers with a new `WKDownload` for the same bytes, and it arrives after this returns —
/// so the row is claimed by id here and the object is put in place when it turns up.
pub(crate) fn resume(id: u64) -> bool {
  let asked = LIVE.with_borrow_mut(|live| {
    let one = live.iter_mut().find(|one| one.id == id)?;
    if one.download.is_some() || one.resuming {
      return None;
    }
    let data = one.resume.take()?;
    let webview = one.webview.clone()?;
    one.resuming = true;
    Some((data, webview))
  });
  let Some((data, webview)) = asked else {
    return false;
  };
  let taken = block2::RcBlock::new(move |download: NonNull<WKDownload>| {
    let download = unsafe { download.as_ref() };
    claim(id, download);
  });
  unsafe { webview.resumeDownloadFromResumeData_completionHandler(&data, &taken) };
  true
}

/// Puts a resumed download back on the row it belongs to, and gives it the delegate that has been
/// waiting for it.
fn claim(id: u64, download: &WKDownload) {
  let delegate = LIVE.with_borrow_mut(|live| {
    let one = live.iter_mut().find(|one| one.id == id)?;
    one.resuming = false;
    if one.download.is_some() {
      // The destination was decided first and has already claimed it.
      return None;
    }
    one.download = Some(download.retain());
    Some(one.delegate.clone())
  });
  let Some(delegate) = delegate else {
    return;
  };
  unsafe { download.setDelegate(Some(ProtocolObject::from_ref(&*delegate))) };
}

/// The row a download belongs to when it is one WebKit has just resumed, rather than one being
/// offered for the first time.
///
/// Whether the destination is decided again on a resume is WebKit's business and has changed
/// before. Answering with the path the partial file is already under costs nothing if it is never
/// asked, and is the only right answer if it is.
fn claim_resumed(download: &WKDownload) -> Option<PathBuf> {
  LIVE.with_borrow_mut(|live| {
    let one = live
      .iter_mut()
      .find(|one| matches(one, download) || (one.resuming && one.download.is_none()))?;
    one.resuming = false;
    one.download = Some(download.retain());
    Some(one.destination.clone())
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

/// Whether a download that has not started yet could be paused and taken up again.
///
/// Asked of the response rather than of the download, because it is a fact about the server: a
/// transfer resumes by asking for the rest of it, and a response that did not say how long it is
/// or that it will serve a range cannot be asked. WebKit answers the same question by handing back
/// no resume data — but only after the transfer has been cancelled, which is far too late to be
/// deciding whether to offer somebody a Pause.
pub fn download_can_resume(id: u64) -> bool {
  OFFERED.with_borrow(|offered| offered.is_some_and(|(offered, can)| offered == id && can))
}

/// The conditions the platform documents for producing resume data: the rest of
/// the file can be asked for, and there is something to check that what comes
/// back is still the same file. A declared length is deliberately not among them
/// — a chunked response can be resumed perfectly well; all it cannot do is say
/// how far along it is.
fn can_resume(response: &NSURLResponse) -> bool {
  let Some(http) = response.downcast_ref::<NSHTTPURLResponse>() else {
    return false;
  };
  let serves_ranges = header(http, "Accept-Ranges")
    .is_some_and(|value| value.split(',').any(|unit| unit.trim() == "bytes"));
  let vouches = header(http, "ETag").is_some() || header(http, "Last-Modified").is_some();
  serves_ranges && vouches
}

fn header(response: &NSHTTPURLResponse, name: &str) -> Option<String> {
  let field = NSString::from_str(name);
  unsafe { response.valueForHTTPHeaderField(&field) }
    .map(|value| value.to_string().to_ascii_lowercase())
    .filter(|value| !value.is_empty())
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

fn answer(completion_handler: &block2::Block<dyn Fn(*const NSURL)>, path: &Path) {
  let path = NSString::from_str(&path.display().to_string());
  let ns_url = unsafe { NSURL::fileURLWithPath_isDirectory(&path, false) };
  (*completion_handler).call((Retained::as_ptr(&ns_url),));
}

pub(crate) fn download_policy(
  this: &WryDownloadDelegate,
  download: &WKDownload,
  response: &NSURLResponse,
  suggested_filename: &NSString,
  completion_handler: &block2::Block<dyn Fn(*const NSURL)>,
) {
  // A download taken up again is not a download being offered. Nothing is asked and no row is
  // made: the one it is continuing is still on the list, under the name it was promised.
  if let Some(destination) = claim_resumed(download) {
    answer(completion_handler, &destination);
    return;
  }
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

    OFFERED.with_borrow_mut(|offered| *offered = Some((id, can_resume(response))));
    let allowed = started_fn.borrow_mut()(started, &mut download_destination);
    OFFERED.with_borrow_mut(|offered| *offered = None);
    if !allowed {
      (*completion_handler).call((null_mut(),));
      return;
    }

    LIVE.with_borrow_mut(|live| {
      live.push(Live {
        id,
        download: Some(download.retain()),
        delegate: this.retain(),
        webview: this.ivars().webview.load(),
        url,
        destination: download_destination.clone(),
        resume: None,
        resuming: false,
      })
    });

    answer(completion_handler, &download_destination);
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

/// A transfer that stopped without finishing, which is not always a transfer that is over.
///
/// WebKit hands back resume data whenever there is any, and it is the difference between a
/// download that has failed and one that is waiting to be taken up again. The row is kept where
/// there is some — [`resumable`] is how anybody asks — and the ending is reported either way, since
/// what stopped stopped.
pub(crate) fn download_did_fail(
  this: &WryDownloadDelegate,
  download: &WKDownload,
  error: &NSError,
  resume_data: Option<&NSData>,
) {
  #[cfg(debug_assertions)]
  {
    let description = error.localizedDescription().to_string();
    eprintln!("Download failed with error: {description}");
  }
  #[cfg(not(debug_assertions))]
  let _ = error;

  let kept = resume_data.filter(|data| !data.is_empty());
  let ended = LIVE.with_borrow_mut(|live| {
    let at = live.iter().position(|one| matches(one, download))?;
    let one = &mut live[at];
    let ending = (one.id, one.url.clone());
    one.download = None;
    one.resuming = false;
    one.resume = kept.map(|data| data.retain());
    if one.resume.is_none() || one.webview.is_none() {
      live.remove(at);
    }
    Some(ending)
  });
  let Some((id, url)) = ended else {
    return;
  };
  if let Some(completed_fn) = this.ivars().completed.clone() {
    completed_fn(id, url, None, false);
  }
}
