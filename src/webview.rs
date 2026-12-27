//! A native `WKWebView` embedded in a GPUI window via GPUI's native-view API.
//!
//! A real web page can't be drawn by GPUI or a mod, so we hand a `WKWebView` to
//! GPUI through [`gpui::NativeView`]. GPUI composites it beneath its own Metal
//! view, punching a hole where the [`NativeView`] element is painted, and takes
//! care of the view's frame, visibility, z-order (dialogs/menus show above it),
//! cursor, focus, and keyboard routing. This module only owns the `WKWebView`
//! for control (load, history, current URL) and shows an error page on failure.
//!
//! Written against objc2 0.6 / objc2-app-kit 0.3 / objc2-web-kit 0.3.
//! Everything here must run on the main thread.

use std::cell::Cell;
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;

use gpui::{App, NativeView, Window};
use objc2::rc::Retained;
use objc2::runtime::{Bool, ProtocolObject};
use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::NSOpenPanel;
use objc2_foundation::{
    NSArray, NSError, NSObject, NSObjectProtocol, NSRect, NSPoint, NSSize, NSString, NSURL,
    NSURLAuthenticationChallenge, NSURLAuthenticationMethodHTTPBasic,
    NSURLAuthenticationMethodHTTPDigest, NSURLAuthenticationMethodNTLM, NSURLCredential,
    NSURLCredentialPersistence, NSURLRequest, NSURLResponse, NSURLSessionAuthChallengeDisposition,
};
use objc2_web_kit::{
    WKContentWorld, WKDownload, WKDownloadDelegate, WKFrameInfo, WKNavigation, WKNavigationAction,
    WKNavigationActionPolicy, WKNavigationDelegate, WKNavigationResponse, WKNavigationResponsePolicy,
    WKNavigationType, WKOpenPanelParameters, WKScriptMessage, WKScriptMessageHandler, WKUIDelegate,
    WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView,
    WKWebViewConfiguration, WKWindowFeatures,
};

/// Injected at document start: force a responsive viewport so pages lay out to
/// the panel's width instead of a fixed desktop width that scrolls sideways.
const VIEWPORT_JS: &str = "(function(){function f(){var m=document.querySelector('meta[name=viewport]');\
if(!m){m=document.createElement('meta');m.setAttribute('name','viewport');\
var h=document.head||document.documentElement;h.insertBefore(m,h.firstChild);}\
m.setAttribute('content','width=device-width, initial-scale=1');}\
f();document.addEventListener('DOMContentLoaded',f);})();";

/// The user's Downloads folder (where screenshots are saved), or a temp dir.
fn dirs_downloads() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .map(|h| h.join("Downloads"))
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

/// The open panel's OK response.
const PANEL_OK: isize = 1;

/// A native open panel for `<input type=file>`. `None` on Cancel.
fn open_files(multiple: bool) -> Option<Retained<NSArray<NSURL>>> {
    let mtm = MainThreadMarker::new()?;
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(true);
    panel.setAllowsMultipleSelection(multiple);
    (panel.runModal() == PANEL_OK).then(|| panel.URLs())
}

/// A non-existing path in Downloads for `filename` (WKDownload requires a fresh
/// file), adding " (n)" before the extension on a collision.
fn unique_download_path(filename: &str) -> std::path::PathBuf {
    let dir = dirs_downloads();
    let name = filename.trim();
    let name = if name.is_empty() { "download" } else { name };
    let base = dir.join(name);
    if !base.exists() {
        return base;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for i in 1..1000 {
        let p = dir.join(format!("{stem} ({i}){ext}"));
        if !p.exists() {
            return p;
        }
    }
    base
}

/// Whether a `Content-Disposition` header value asks for the response to be saved.
fn is_attachment(disposition: &str) -> bool {
    let kind = disposition.split(';').next().unwrap_or("").trim();
    kind.eq_ignore_ascii_case("attachment")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_trusted_site_is_the_host_and_port_of_an_https_address() {
        assert_eq!(super::tls_site("https://localhost:8443/a?b#c").as_deref(), Some("localhost:8443"));
        assert_eq!(super::tls_site("https://Dev.Example.com/x").as_deref(), Some("dev.example.com:443"));
        assert_eq!(super::tls_site("https://user:pw@10.0.0.2:444").as_deref(), Some("10.0.0.2:444"));
        assert_eq!(super::tls_site("https://[::1]:8443/").as_deref(), Some("::1:8443"));
        assert_eq!(super::tls_site("https://[::1]/").as_deref(), Some("::1:443"));
        assert_eq!(super::tls_site("http://localhost:8443/"), None);
        assert_eq!(super::tls_site("https:///x"), None);
    }

    #[test]
    fn only_an_attachment_disposition_is_saved() {
        assert!(super::is_attachment("attachment; filename=\"a.txt\""));
        assert!(super::is_attachment(" Attachment"));
        assert!(!super::is_attachment("inline; filename=\"attachment.txt\""));
        assert!(!super::is_attachment(""));
    }
}

/// A download lifecycle event, as JSON the window drains and turns into a toast:
/// `{"state":"start"|"done"|"fail","name":"<file or path>"}`.
fn download_event(state: &str, name: &str) -> String {
    serde_json::json!({ "state": state, "name": name }).to_string()
}

/// Shared slot for the URL most recently asked to load, so the navigation
/// delegate can name the site in an error page.
type LastLoad = Rc<RefCell<Option<String>>>;

/// Shared slot for the URL whose error page is currently shown, so repeated
/// failure callbacks for one navigation don't each push a new history entry.
type ErrorFor = Rc<RefCell<Option<String>>>;

/// Shared slot for an error page the delegate wants shown. Loading HTML *inside*
/// the failure callback is ignored by WKWebView (reentrancy), so the delegate
/// records it here and `WebView::apply_pending_error` loads it on the next frame.
type PendingError = Rc<RefCell<Option<(String, isize)>>>;

/// Shared slot for a string posted from the page's injected JS, or a finished
/// download's path — drained by the window.
type PointMsg = Rc<RefCell<Option<String>>>;

/// A window a page asked for (`target=_blank`, `window.open`, ⌘-click).
pub struct NewWindow {
    pub url: String,
    /// The page's own new window, when a script or a link opened it: showing this
    /// view (instead of loading the address afresh) keeps the two pages connected,
    /// which sign-in pop-ups rely on. `None` for a ⌘-clicked link.
    pub view: Option<Parts>,
}
type NewWindows = Rc<RefCell<Vec<NewWindow>>>;

/// Which JavaScript dialog a page is waiting on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    /// The site asks for a user name and password (HTTP authentication).
    Auth,
}

type AuthDone = block2::RcBlock<dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential)>;

enum DialogDone {
    Alert(block2::RcBlock<dyn Fn()>),
    Confirm(block2::RcBlock<dyn Fn(Bool)>),
    Prompt(block2::RcBlock<dyn Fn(*mut NSString)>),
    Auth(AuthDone),
}

/// A page's `alert` / `confirm` / `prompt`, or a site's request for a user name
/// and password, waiting for the person's answer. The page stays paused until
/// `finish` runs; nothing else in the app does.
struct JsDialog {
    message: String,
    default: String,
    done: Option<DialogDone>,
}

impl JsDialog {
    fn kind(&self) -> DialogKind {
        match self.done {
            Some(DialogDone::Confirm(_)) => DialogKind::Confirm,
            Some(DialogDone::Prompt(_)) => DialogKind::Prompt,
            Some(DialogDone::Auth(_)) => DialogKind::Auth,
            _ => DialogKind::Alert,
        }
    }

    /// `text` is a prompt's answer or the user name; `secret` is the password.
    fn finish(&mut self, ok: bool, text: Option<&str>, secret: Option<&str>) {
        match self.done.take() {
            Some(DialogDone::Alert(done)) => done.call(()),
            Some(DialogDone::Confirm(done)) => done.call((Bool::new(ok),)),
            Some(DialogDone::Prompt(done)) => match text.filter(|_| ok) {
                Some(text) => {
                    let ns = NSString::from_str(text);
                    done.call((Retained::as_ptr(&ns) as *mut NSString,));
                }
                None => done.call((std::ptr::null_mut(),)),
            },
            Some(DialogDone::Auth(done)) => match text.filter(|_| ok) {
                Some(user) => {
                    let cred = NSURLCredential::credentialWithUser_password_persistence(
                        &NSString::from_str(user), &NSString::from_str(secret.unwrap_or_default()), NSURLCredentialPersistence::ForSession,
                    );
                    done.call((NSURLSessionAuthChallengeDisposition::UseCredential, Retained::as_ptr(&cred) as *mut NSURLCredential));
                }
                None => done.call((NSURLSessionAuthChallengeDisposition::CancelAuthenticationChallenge, std::ptr::null_mut())),
            },
            None => {}
        }
    }
}

// WebKit requires every dialog to be answered: a closed tab answers "cancel".
impl Drop for JsDialog {
    fn drop(&mut self) {
        self.finish(false, None, None);
    }
}

type DialogSlot = Rc<RefCell<Option<JsDialog>>>;

/// When the person last sent the page elsewhere (an address, Back, Reload) and
/// the new page has not arrived yet. A page being left can't hold the person
/// with one dialog after another: until the new page arrives its dialogs are
/// answered "cancel" at once.
type Leaving = Rc<Cell<Option<std::time::Instant>>>;
const LEAVING_FOR: std::time::Duration = std::time::Duration::from_secs(5);

struct NavDelegateIvars {
    last_load: LastLoad,
    error_for: ErrorFor,
    pending_error: PendingError,
    /// The address whose certificate error page is showing, if any: only that
    /// page's "open anyway" link is honored.
    cert_error: ErrorFor,
    /// An address to load again on the next frame (after "open anyway").
    retry: PointMsg,
    /// The destination chosen for the in-progress download (drives `is_downloading`;
    /// its basename names the download in start/fail toasts).
    download_dest: RefCell<Option<String>>,
    /// The latest download lifecycle event (`download_event` JSON), drained by the
    /// window to show a start / complete / failed toast.
    download_msg: PointMsg,
    /// A URL a page asked to open in a new window/tab (`target=_blank`, `window.open`),
    /// drained by the window to open a new browser tab.
    new_window: NewWindows,
    /// Set when the page closed its own window (`window.close()`).
    closed: Rc<Cell<bool>>,
    /// The JavaScript dialog the page is waiting on, and whether the window has
    /// not drawn it yet.
    dialog: DialogSlot,
    dialog_fresh: Rc<Cell<bool>>,
    leaving: Leaving,
    blank: Rc<Cell<bool>>,
    /// A page navigation the allow-list cancelled, drained by the window to toast it.
    blocked: PointMsg,
    /// Whether the "point" picker is active: re-injected after each navigation so
    /// the picker survives redirects and refreshes while it's on.
    point_on: Rc<Cell<bool>>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements; main-thread only.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = NavDelegateIvars]
    #[name = "HerdrWebNavDelegate"]
    struct NavDelegate;

    unsafe impl NSObjectProtocol for NavDelegate {}

    // SAFETY: selectors and signatures match WKNavigationDelegate's optional methods.
    unsafe impl WKNavigationDelegate for NavDelegate {
        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(&self, web_view: &WKWebView, _nav: Option<&WKNavigation>, error: &NSError) {
            self.ivars().leaving.set(None);
            self.show_error(web_view, error);
        }
        // The new page has arrived: its dialogs are the person's to answer again.
        #[unsafe(method(webView:didCommitNavigation:))]
        fn did_commit(&self, _web_view: &WKWebView, _nav: Option<&WKNavigation>) {
            self.ivars().leaving.set(None);
        }
        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(&self, web_view: &WKWebView, _nav: Option<&WKNavigation>, error: &NSError) {
            self.show_error(web_view, error);
        }
        // A response the view can't display (an attachment or unknown type) becomes
        // a download instead of a blank page.
        // Cmd-click or middle-click a link → open it in a new tab (like a browser),
        // by cancelling the in-place navigation and posting the URL as a new window.
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_action(&self, _web_view: &WKWebView, action: &WKNavigationAction, handler: &block2::DynBlock<dyn Fn(WKNavigationActionPolicy)>) {
            // The certificate error page's "open anyway" link. Honored only while
            // that page is the one showing, so no website can trust a host for you.
            let target = unsafe { action.request().URL().and_then(|u| u.absoluteString()) }.map(|u| u.to_string());
            if target.as_deref().is_some_and(|u| u.starts_with(PROCEED_URL)) {
                let shown = unsafe { _web_view.URL().and_then(|u| u.absoluteString()) }.map(|u| u.to_string());
                let failed = self.ivars().cert_error.borrow().clone();
                // (The view may spell the same address slightly differently, so
                // compare the sites.)
                let shown_site = shown.as_deref().and_then(tls_site);
                if let Some(url) = failed
                    && let Some(site) = tls_site(&url)
                    && shown_site.as_deref() == Some(site.as_str())
                {
                    TRUSTED_SITES.with_borrow_mut(|t| t.insert(site));
                    self.ivars().retry.replace(Some(url));
                }
                handler.call((WKNavigationActionPolicy::Cancel,));
                return;
            }
            let to_new_tab = unsafe {
                action.navigationType() == WKNavigationType::LinkActivated
                    && (action.modifierFlags().0 & objc2_app_kit::NSEventModifierFlags::Command.0 != 0
                        || action.buttonNumber() == 2)
            };
            if to_new_tab
                && let Some(url) = unsafe { action.request().URL().and_then(|u| u.absoluteString()) }
            {
                self.ivars().new_window.borrow_mut().push(NewWindow { url: url.to_string(), view: None });
                handler.call((WKNavigationActionPolicy::Cancel,));
                return;
            }
            // The allow-list covers the page's own navigations (links, redirects,
            // scripts), not only addresses typed into the bar.
            let is_main = unsafe { action.targetFrame().is_some_and(|f| f.isMainFrame()) };
            let main_frame_url = target.clone().filter(|_| is_main);
            if let Some(url) = main_frame_url
                && (url.starts_with("http://") || url.starts_with("https://"))
                && !crate::window::web_host_allowed(&url)
            {
                self.ivars().blocked.replace(Some(url));
                handler.call((WKNavigationActionPolicy::Cancel,));
                return;
            }
            // A window opened empty has an address of its own once it goes somewhere.
            if is_main && target.as_deref().is_some_and(|u| !u.is_empty() && u != "about:blank") {
                self.ivars().blank.set(false);
            }
            handler.call((WKNavigationActionPolicy::Allow,));
        }
        // Refresh the favicon after every completed navigation — including Back/
        // Forward bfcache restores, where injected user scripts don't re-run.
        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish(&self, web_view: &WKWebView, _navigation: Option<&WKNavigation>) {
            unsafe { web_view.evaluateJavaScript_completionHandler(&NSString::from_str(FAVICON_JS), None) };
            if self.ivars().point_on.get() {
                eval_in_point_world(web_view, &point_on_js());
            }
        }
        #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
        fn decide_response(&self, _web_view: &WKWebView, response: &WKNavigationResponse, handler: &block2::DynBlock<dyn Fn(WKNavigationResponsePolicy)>) {
            // A server that says "attachment" wants the response saved, even when
            // the type (text, an image, a PDF) is one the view could show.
            let attachment = unsafe { response.response() }
                .downcast_ref::<objc2_foundation::NSHTTPURLResponse>()
                .and_then(|http| http.valueForHTTPHeaderField(&NSString::from_str("Content-Disposition")))
                .is_some_and(|v| is_attachment(&v.to_string()));
            let policy = if attachment || !unsafe { response.canShowMIMEType() } {
                WKNavigationResponsePolicy::Download
            } else {
                WKNavigationResponsePolicy::Allow
            };
            handler.call((policy,));
        }
        #[unsafe(method(webView:navigationResponse:didBecomeDownload:))]
        fn response_became_download(&self, _web_view: &WKWebView, _response: &WKNavigationResponse, download: &WKDownload) {
            unsafe { download.setDelegate(Some(ProtocolObject::from_ref(self))) };
        }
        #[unsafe(method(webView:navigationAction:didBecomeDownload:))]
        fn action_became_download(&self, _web_view: &WKWebView, _action: &WKNavigationAction, download: &WKDownload) {
            unsafe { download.setDelegate(Some(ProtocolObject::from_ref(self))) };
        }
        // HTTP basic/digest/NTLM auth: prompt for a username and password. Anything
        // else (server trust, etc.) uses the default handling.
        #[unsafe(method(webView:didReceiveAuthenticationChallenge:completionHandler:))]
        fn auth_challenge(&self, _web_view: &WKWebView, challenge: &NSURLAuthenticationChallenge, handler: &block2::DynBlock<dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential)>) {
            // WebKit can hand over a proxy that forwards to the real challenge; debug
            // builds check that a method exists on the class, so ask the target itself.
            let target: *mut NSURLAuthenticationChallenge = unsafe { msg_send![challenge, forwardingTargetForSelector: objc2::sel!(protectionSpace)] };
            // SAFETY: the target, when there is one, is the challenge the proxy keeps alive.
            let challenge = unsafe { target.as_ref() }.unwrap_or(challenge);
            let space = challenge.protectionSpace();
            let method = space.authenticationMethod().to_string();
            let password_based = unsafe {
                [NSURLAuthenticationMethodHTTPBasic, NSURLAuthenticationMethodHTTPDigest, NSURLAuthenticationMethodNTLM]
                    .iter().any(|c| c.to_string() == method)
            };
            // A site the person chose to open despite its certificate (this run only).
            if method == unsafe { objc2_foundation::NSURLAuthenticationMethodServerTrust }.to_string()
                && TRUSTED_SITES.with_borrow(|t| t.contains(&format!("{}:{}", space.host().to_string().to_ascii_lowercase(), space.port())))
            {
                // SAFETY: `serverTrust` is the trust object of this challenge, non-null
                // for a server-trust challenge; `credentialForTrust:` only wraps it.
                let trust: *mut SecTrust = unsafe { msg_send![&*space, serverTrust] };
                if !trust.is_null() {
                    let cred: Retained<NSURLCredential> = unsafe { msg_send![objc2::class!(NSURLCredential), credentialForTrust: trust] };
                    handler.call((NSURLSessionAuthChallengeDisposition::UseCredential, Retained::as_ptr(&cred) as *mut NSURLCredential));
                    return;
                }
            }
            // The site wants a user name and password: ask in the tab (the window
            // draws the form above the page), and again after a wrong answer.
            if password_based {
                let host = match space.port() {
                    80 | 443 | 0 => space.host().to_string(),
                    port => format!("{}:{port}", space.host()),
                };
                let user = challenge.proposedCredential().and_then(|c| c.user()).map(|u| u.to_string()).unwrap_or_default();
                let message = if challenge.previousFailureCount() == 0 {
                    format!("{host} asks for a user name and password.")
                } else {
                    format!("That user name or password was not accepted by {host}.")
                };
                self.ask(message, user, DialogDone::Auth(handler.copy()));
                return;
            }
            handler.call((NSURLSessionAuthChallengeDisposition::PerformDefaultHandling, std::ptr::null_mut()));
        }
    }

    // SAFETY: selectors/signatures match WKUIDelegate. These give the page the UI it
    // expects: new-window links, JS dialogs, and file pickers.
    unsafe impl WKUIDelegate for NavDelegate {
        // `target=_blank` / `window.open`: the page gets a real new window, shown
        // as a new browser tab. Returning it (not nil) is what gives the opener its
        // `window.open` result and the new page its `window.opener`.
        #[unsafe(method(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn create_web_view(&self, _web_view: &WKWebView, config: &WKWebViewConfiguration, action: &WKNavigationAction, _features: &WKWindowFeatures) -> *mut WKWebView {
            let url = unsafe { action.request().URL().and_then(|u| u.absoluteString()) }.map(|u| u.to_string()).unwrap_or_default();
            // A site outside the allow-list gets no window: the window toasts it.
            if (url.starts_with("http://") || url.starts_with("https://")) && !crate::window::web_host_allowed(&url) {
                self.ivars().new_window.borrow_mut().push(NewWindow { url, view: None });
                return std::ptr::null_mut();
            }
            let Some(mtm) = MainThreadMarker::new() else { return std::ptr::null_mut() };
            let parts = Parts::build(mtm, Some(config));
            if url.is_empty() || url == "about:blank" {
                parts.blank.set(true);
            } else {
                parts.last_load.replace(Some(url.clone()));
            }
            let view = Retained::as_ptr(&parts.webview) as *mut WKWebView;
            self.ivars().new_window.borrow_mut().push(NewWindow { url, view: Some(parts) });
            view
        }
        // `window.close()` on a window a script opened: close its tab.
        #[unsafe(method(webViewDidClose:))]
        fn did_close(&self, _web_view: &WKWebView) {
            self.ivars().closed.set(true);
        }
        // JavaScript dialogs wait in the tab (the window draws them above the page)
        // instead of stopping the whole app with a modal alert.
        #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn js_alert(&self, _web_view: &WKWebView, message: &NSString, _frame: &WKFrameInfo, handler: &block2::DynBlock<dyn Fn()>) {
            self.ask(message.to_string(), String::new(), DialogDone::Alert(handler.copy()));
        }
        #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn js_confirm(&self, _web_view: &WKWebView, message: &NSString, _frame: &WKFrameInfo, handler: &block2::DynBlock<dyn Fn(Bool)>) {
            self.ask(message.to_string(), String::new(), DialogDone::Confirm(handler.copy()));
        }
        #[unsafe(method(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:))]
        fn js_prompt(&self, _web_view: &WKWebView, prompt: &NSString, default_text: Option<&NSString>, _frame: &WKFrameInfo, handler: &block2::DynBlock<dyn Fn(*mut NSString)>) {
            let default = default_text.map(|s| s.to_string()).unwrap_or_default();
            self.ask(prompt.to_string(), default, DialogDone::Prompt(handler.copy()));
        }
        #[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
        fn open_panel(&self, _web_view: &WKWebView, params: &WKOpenPanelParameters, _frame: &WKFrameInfo, handler: &block2::DynBlock<dyn Fn(*mut NSArray<NSURL>)>) {
            let multiple = unsafe { params.allowsMultipleSelection() };
            let urls = open_files(multiple);
            let ptr = urls.as_ref().map_or(std::ptr::null_mut(), |a| Retained::as_ptr(a) as *mut NSArray<NSURL>);
            handler.call((ptr,));
        }
    }

    // SAFETY: selectors/signatures match WKDownloadDelegate.
    unsafe impl WKDownloadDelegate for NavDelegate {
        #[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
        fn decide_destination(&self, _download: &WKDownload, _response: &NSURLResponse, suggested: &NSString, handler: &block2::DynBlock<dyn Fn(*mut NSURL)>) {
            let path = unique_download_path(&suggested.to_string());
            let s = path.to_string_lossy().into_owned();
            self.ivars().download_dest.replace(Some(s.clone()));
            // Announce the start so the window shows a "Downloading…" toast — clicking
            // a download link otherwise gives no feedback until the file lands.
            let name = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| s.clone());
            self.ivars().download_msg.replace(Some(download_event("start", &name)));
            let url = NSURL::fileURLWithPath(&NSString::from_str(&s));
            handler.call((Retained::as_ptr(&url) as *mut NSURL,));
        }
        #[unsafe(method(downloadDidFinish:))]
        fn download_finished(&self, _download: &WKDownload) {
            if let Some(path) = self.ivars().download_dest.borrow_mut().take() {
                self.ivars().download_msg.replace(Some(download_event("done", &path)));
            }
        }
        // A download that fails midway must say so: without this the toast never
        // comes and the user can't tell a stalled download from a finished one.
        #[unsafe(method(download:didFailWithError:resumeData:))]
        fn download_failed(&self, _download: &WKDownload, _error: &NSError, _resume: *mut objc2_foundation::NSData) {
            let dest = self.ivars().download_dest.borrow_mut().take();
            let name = dest
                .as_deref()
                .and_then(|p| std::path::Path::new(p).file_name().map(|f| f.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "A file".to_owned());
            self.ivars().download_msg.replace(Some(download_event("fail", &name)));
        }
    }
);

impl NavDelegate {
    #[allow(clippy::too_many_arguments)]
    fn new(mtm: MainThreadMarker, last_load: LastLoad, error_for: ErrorFor, pending_error: PendingError, cert_error: ErrorFor, retry: PointMsg, download_msg: PointMsg, new_window: NewWindows, closed: Rc<Cell<bool>>, dialog: DialogSlot, dialog_fresh: Rc<Cell<bool>>, leaving: Leaving, blank: Rc<Cell<bool>>, blocked: PointMsg, point_on: Rc<Cell<bool>>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(NavDelegateIvars {
            last_load,
            error_for,
            pending_error,
            cert_error,
            retry,
            download_dest: RefCell::new(None),
            download_msg,
            new_window,
            closed,
            dialog,
            dialog_fresh,
            leaving,
            blank,
            blocked,
            point_on,
        });
        // SAFETY: `NSObject`'s `init` is its designated initializer.
        unsafe { msg_send![super(this), init] }
    }

    /// Hold a JavaScript dialog for the window to draw. (Replacing one that was
    /// never answered cancels it, through its `Drop`.)
    fn ask(&self, message: String, default: String, done: DialogDone) {
        // (A request to sign in belongs to the page being opened, not the one left.)
        if !matches!(done, DialogDone::Auth(_)) && self.ivars().leaving.get().is_some_and(|since| since.elapsed() < LEAVING_FOR) {
            JsDialog { message, default, done: Some(done) }.finish(false, None, None);
            return;
        }
        let old = self.ivars().dialog.replace(Some(JsDialog { message, default, done: Some(done) }));
        drop(old);
        self.ivars().dialog_fresh.set(true);
    }

    /// Note a failed load so `apply_pending_error` can show a "can't be reached"
    /// page next frame — loading it here (inside the failure callback) is ignored.
    fn show_error(&self, web_view: &WKWebView, error: &NSError) {
        // NSURLErrorCancelled (-999) isn't a real failure: it fires when a load is
        // superseded — navigating away, or a server redirect (e.g. google.com →
        // www.google.com) while going Back. Showing an error here would hijack the
        // navigation (loading a stale error page), so ignore it.
        if error.code() == -999 {
            return;
        }
        // Nor is WebKit's "frame load interrupted" (102): the navigation became a
        // download, which is reported by its own toast. An error page here would
        // replace the page the person was on, and cancels the download.
        if error.code() == 102 && error.domain().to_string() == "WebKitErrorDomain" {
            return;
        }
        // If a newer navigation is already loading, this stale failure isn't a dead
        // end worth showing.
        if unsafe { web_view.isLoading() } {
            return;
        }
        let url = failing_url(error).or_else(|| self.ivars().last_load.borrow().clone());
        // One failed navigation fires several callbacks (-999, -1005, …); queue the
        // error page once so it adds a single history entry, not one per callback.
        // `load`/`back`/`forward`/`reload` clear this so the error can show again.
        if *self.ivars().error_for.borrow() == url {
            return;
        }
        self.ivars().error_for.replace(url.clone());
        if let Some(url) = url {
            self.ivars().pending_error.replace(Some((url, error.code())));
        }
    }
}

struct PointIvars {
    /// The latest element the "point" picker posted.
    point: PointMsg,
    /// The latest favicon data URL the page posted.
    favicon: PointMsg,
    /// The latest `{current,total}` the find JS posted.
    find: PointMsg,
    /// The address of a pop-up the page tried to open and was refused.
    popup: PointMsg,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements; main-thread only.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = PointIvars]
    #[name = "HerdrPointHandler"]
    struct PointHandler;

    unsafe impl NSObjectProtocol for PointHandler {}

    // SAFETY: selector/signature match WKScriptMessageHandler's required method.
    unsafe impl WKScriptMessageHandler for PointHandler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive(&self, _ucc: &WKUserContentController, message: &WKScriptMessage) {
            let (name, body) = unsafe { (message.name().to_string(), message.body()) };
            if let Ok(s) = body.downcast::<NSString>() {
                let slot = match name.as_str() {
                    "herdrFavicon" => &self.ivars().favicon,
                    "herdrFind" => &self.ivars().find,
                    "herdrPopup" => &self.ivars().popup,
                    _ => &self.ivars().point,
                };
                slot.replace(Some(s.to_string()));
            }
        }
    }
);

impl PointHandler {
    fn new(mtm: MainThreadMarker, point: PointMsg, favicon: PointMsg, find: PointMsg, popup: PointMsg) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PointIvars { point, favicon, find, popup });
        // SAFETY: `NSObject`'s `init` is its designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// Injected at document start: tell herdr when `window.open` was refused (a
/// pop-up opened without a click), so it can say so and offer to allow the site.
/// WebKit reports nothing for a refused pop-up; the page only sees `null`.
const POPUP_JS: &str = r#"(function(){var o=window.open;if(typeof o!=='function'||o.__herdr)return;
var w=function(){var r=o.apply(this,arguments);
if(!r){try{window.webkit.messageHandlers.herdrPopup.postMessage(String(arguments[0]||''));}catch(_){}}
return r;};
w.__herdr=1;try{w.toString=function(){return o.toString();};}catch(_){}
window.open=w;})();"#;

/// Injected at document start: clear the tab's favicon as each navigation begins,
/// so a page whose icon can't be fetched shows the globe rather than keeping the
/// previous page's favicon. The document-end `FAVICON_JS` then posts the real one.
const FAVICON_CLEAR_JS: &str = r#"(function(){try{window.webkit.messageHandlers.herdrFavicon.postMessage("");}catch(_){}})();"#;

/// Evaluated on every `didFinishNavigation` (so it also runs on Back/Forward
/// bfcache restores, where injected user scripts don't re-run): first clear the
/// tab's favicon, then report the current page's as a data URL. Reading it via
/// `<img>`+`<canvas>` (not `fetch`, which strict-CSP sites like google block);
/// `crossOrigin` lets a CORS-enabled cross-origin icon avoid tainting the canvas.
const FAVICON_JS: &str = r#"(function(){
try{window.webkit.messageHandlers.herdrFavicon.postMessage("");}catch(_){}
try{
var l=document.querySelector('link[rel~="icon"],link[rel="shortcut icon"],link[rel="apple-touch-icon"]');
var href=l&&l.href?l.href:(location.origin+'/favicon.ico');
// Load via <img> (img-src) rather than fetch (connect-src), which strict-CSP
// sites like google.com block; draw to a canvas and post PNG. Same-origin icons
// don't taint the canvas; a cross-origin one that does just posts nothing.
var img=new Image();
// Request with CORS so a cross-origin icon that allows it (e.g. google's on
// gstatic) doesn't taint the canvas; same-origin icons are unaffected.
img.crossOrigin='anonymous';
img.onload=function(){try{
var w=img.naturalWidth||32,h=img.naturalHeight||32;
var cv=document.createElement('canvas');cv.width=w;cv.height=h;
cv.getContext('2d').drawImage(img,0,0,w,h);
window.webkit.messageHandlers.herdrFavicon.postMessage(cv.toDataURL('image/png'));
}catch(_){}};
img.onerror=function(){};
img.src=href;
}catch(_){}
})();"#;

/// Injected at document end: an in-page finder using the CSS Custom Highlight API
/// (so it highlights without mutating the DOM) that reports `{current,total}` to
/// the `herdrFind` handler. `window.__herdrFind(query, "next"|"prev"|"start"|"clear")`.
const FIND_JS: &str = r#"(function(){
if(window.__herdrFind)return;
var ranges=[],idx=-1,lastQ=null;
var st=document.createElement('style');
st.textContent='::highlight(herdr-find){background:#ffd54a;color:#000}::highlight(herdr-find-current){background:#ff8a3d;color:#000}';
(document.head||document.documentElement).appendChild(st);
function post(){try{window.webkit.messageHandlers.herdrFind.postMessage(JSON.stringify({current:ranges.length?idx+1:0,total:ranges.length}));}catch(_){}}
function clearHi(){if(window.CSS&&CSS.highlights){CSS.highlights.delete('herdr-find');CSS.highlights.delete('herdr-find-current');}}
function paint(){if(!(window.CSS&&CSS.highlights))return;clearHi();if(!ranges.length)return;var rest=ranges.slice();var cur=rest.splice(idx,1)[0];if(rest.length)CSS.highlights.set('herdr-find',new Highlight(...rest));if(cur){CSS.highlights.set('herdr-find-current',new Highlight(cur));try{var el=cur.startContainer.parentElement;if(el)el.scrollIntoView({block:'center'});}catch(_){}}}
// Words are found across inline elements (a link or bold part inside a
// sentence) but not across blocks, and any run of spaces or line breaks in the
// page counts as one space: the page's text is gathered block by block with a
// note of where each character came from.
var INL={A:1,ABBR:1,B:1,BDI:1,BDO:1,BIG:1,CITE:1,CODE:1,DEL:1,DFN:1,EM:1,FONT:1,I:1,INS:1,KBD:1,LABEL:1,MARK:1,NOBR:1,Q:1,S:1,SAMP:1,SMALL:1,SPAN:1,STRIKE:1,STRONG:1,SUB:1,SUP:1,TIME:1,TT:1,U:1,VAR:1};
function blockOf(n){var p=n.parentNode;while(p&&p.nodeType===1&&INL[p.nodeName])p=p.parentNode;return p;}
function scan(q){
var out=[],ql=q.toLowerCase().replace(/\s+/g,' ');if(!ql)return out;
var w=document.createTreeWalker(document.body,NodeFilter.SHOW_TEXT,{acceptNode:function(n){var p=n.parentNode;if(!p)return NodeFilter.FILTER_REJECT;var t=p.nodeName;if(t==='SCRIPT'||t==='STYLE'||t==='NOSCRIPT'||t==='TEXTAREA')return NodeFilter.FILTER_REJECT;return n.nodeValue?NodeFilter.FILTER_ACCEPT:NodeFilter.FILTER_REJECT;}});
var node,cur=null,chars=[],ns=[],os=[];
function flush(){if(chars.length>=ql.length){var text=chars.join(''),i=0;while((i=text.indexOf(ql,i))!==-1){var e=i+ql.length-1;try{var r=document.createRange();r.setStart(ns[i],os[i]);r.setEnd(ns[e],os[e]+1);out.push(r);}catch(_){}i+=ql.length;}}chars=[];ns=[];os=[];}
while(node=w.nextNode()){var b=blockOf(node);if(b!==cur){flush();cur=b;}
var v=node.nodeValue;for(var k=0;k<v.length;k++){var ch=v.charAt(k);
if(ch===' '||ch==='\n'||ch==='\t'||ch==='\r'||ch==='\u00a0'||ch==='\f'){if(chars.length&&chars[chars.length-1]===' ')continue;ch=' ';}
else{var lc=ch.toLowerCase();if(lc.length===1)ch=lc;}
chars.push(ch);ns.push(node);os.push(k);}}
flush();return out;}
window.__herdrFind=function(q,dir){
if(dir==='clear'||!q){ranges=[];idx=-1;lastQ=null;clearHi();post();return;}
if(q!==lastQ){lastQ=q;ranges=scan(q);
idx=ranges.length?0:-1;
}else if(dir==='start'){idx=ranges.length?0:-1;}
else if(ranges.length){idx=(idx+(dir==='prev'?-1:1)+ranges.length)%ranges.length;}
paint();post();
};
})();"#;

/// Enters "point" mode in the page: hover outlines the element under the cursor
/// and names it in a label pinned to the viewport's top-left; a click captures its
/// context and posts it to the `herdrPoint` handler, then exits. Injected on demand
/// (not at document start). A template — `point_on_js` fills the `__…__` colors from
/// the live theme so the outline and label match the app (and aren't a stray blue).
const POINT_ON_TMPL: &str = r#"(function(){
if(window.__herdrPick)return;
var box=document.createElement('div');
box.style.cssText='position:fixed;z-index:2147483647;pointer-events:none;border:1px solid __ACCENT__;background:__ACCENT_FILL__;border-radius:3px;display:none';
(document.body||document.documentElement).appendChild(box);
// A label naming the hovered element, anchored to its outline's top-left corner
// (DevTools-style), flipping just inside when there's no room above or to the left.
var lbl=document.createElement('div');
lbl.style.cssText='position:fixed;z-index:2147483647;pointer-events:none;box-sizing:border-box;max-width:calc(100vw - 16px);overflow:hidden;text-overflow:ellipsis;white-space:nowrap;background:__LBG__;color:__LFG__;border:1px solid __LBORDER__;border-radius:6px;padding:3px 8px;font:12px/1.4 -apple-system,BlinkMacSystemFont,system-ui,sans-serif;box-shadow:0 1px 4px rgba(0,0,0,0.28);display:none';
(document.body||document.documentElement).appendChild(lbl);
var cur=null,lx=0,ly=0;
// A precise CSS selector (tag plus id or classes, DevTools' `h1#entry-title` form)
// — sent to the agent so it can target the exact element.
function sel(el){if(!el||el===document.body)return 'body';var n=el.tagName.toLowerCase();if(el.id){n+='#'+el.id;}else if(el.className&&typeof el.className==='string'){var c=el.className.trim().split(/\s+/).slice(0,2).filter(Boolean);if(c.length)n+='.'+c.join('.');}return n;}
// The label: a leaf reads as its tag plus its own text (`h1 "Title"`), while a
// container — where the tag alone (`div`) says little — reads as its selector
// (`header.entry-header`) to tell it apart from its neighbours.
function desc(el){if(el.children&&el.children.length)return sel(el);var n=(el===document.body)?'body':el.tagName.toLowerCase();var t=(el.textContent||'').replace(/\s+/g,' ').trim();if(t&&t.length<=60)return n+' "'+t+'"';return n;}
function at(x,y){var el=document.elementFromPoint(x,y);if(!el||el===box||el===lbl){box.style.display='none';lbl.style.display='none';cur=null;return;}cur=el;var r=el.getBoundingClientRect();box.style.display='block';box.style.left=r.left+'px';box.style.top=r.top+'px';box.style.width=r.width+'px';box.style.height=r.height+'px';lbl.textContent=desc(el);lbl.style.display='block';var lw=lbl.offsetWidth,lh=lbl.offsetHeight;var lt=r.top-lh-2;if(lt<2)lt=r.top+2;if(lt<2)lt=2;var bot=window.innerHeight-lh-2;if(lt>bot)lt=Math.max(2,bot);var ll=r.left;if(ll<2)ll=2;var mx=window.innerWidth-lw-2;if(ll>mx)ll=Math.max(2,mx);lbl.style.left=ll+'px';lbl.style.top=lt+'px';}
function mv(e){lx=e.clientX;ly=e.clientY;at(lx,ly);}
// Scrolling moves elements under a stationary cursor: re-hit-test at the last
// pointer so the outline tracks what's actually there, not a stale rect.
function scl(){at(lx,ly);}
function styles(el){try{var cs=getComputedStyle(el);var props=['display','position','width','height','margin','padding','color','background-color','font-size','font-weight','line-height','border','border-radius','box-shadow','flex','gap','align-items','justify-content','text-align','opacity','z-index','overflow'];var out=[];for(var i=0;i<props.length;i++){var v=cs.getPropertyValue(props[i]);if(v&&v!=='none'&&v!=='normal'&&v!=='auto'&&v!=='0px'&&v!=='rgba(0, 0, 0, 0)')out.push(props[i]+': '+v);}return out.join('; ');}catch(_){return '';}}
function stop(e){e.preventDefault();e.stopPropagation();if(e.stopImmediatePropagation)e.stopImmediatePropagation();}
function clk(e){stop(e);var el=cur||e.target;var info={url:location.href,title:document.title,tag:el.tagName.toLowerCase(),selector:sel(el),text:(el.innerText||el.textContent||'').trim().slice(0,600),html:(el.outerHTML||'').slice(0,2000),css:styles(el)};try{window.webkit.messageHandlers.herdrPoint.postMessage(JSON.stringify(info));}catch(_){}
if(window.__herdrPickOff)window.__herdrPickOff();}
function esc(e){if(e.key==='Escape'){stop(e);try{window.webkit.messageHandlers.herdrPoint.postMessage('__cancel__');}catch(_){}if(window.__herdrPickOff)window.__herdrPickOff();}}
// Clickable components often navigate on mousedown/pointerdown, which fire
// before click: swallow every pointer/mouse event in the capture phase so the
// page's own handlers never run. We still capture the element on click.
var ls=[['mousemove',mv],['scroll',scl],['click',clk],['keydown',esc]];
var swallow=['mousedown','mouseup','pointerdown','pointerup','auxclick','dblclick','contextmenu'];
for(var i=0;i<swallow.length;i++)ls.push([swallow[i],stop]);
// A stylesheet beats per-element cursor rules: buttons/links keep their
// pointer cursor otherwise, so hovering one would switch away from crosshair.
var sty=document.createElement('style');sty.textContent='*{cursor:crosshair!important}';
(document.head||document.documentElement).appendChild(sty);
window.__herdrPick={ls:ls,box:box,lbl:lbl,sty:sty};
window.__herdrPickOff=function(){var p=window.__herdrPick;if(!p)return;for(var i=0;i<p.ls.length;i++)document.removeEventListener(p.ls[i][0],p.ls[i][1],true);if(p.box&&p.box.parentNode)p.box.parentNode.removeChild(p.box);if(p.lbl&&p.lbl.parentNode)p.lbl.parentNode.removeChild(p.lbl);if(p.sty&&p.sty.parentNode)p.sty.parentNode.removeChild(p.sty);window.__herdrPick=null;};
for(var j=0;j<ls.length;j++)document.addEventListener(ls[j][0],ls[j][1],true);
})();"#;

/// Fill `POINT_ON_TMPL`'s color placeholders from the live theme: the outline uses
/// the app's `accent` (the blue the address bar and the rest of the UI use), and the
/// label uses the popover/foreground/border tokens.
fn point_on_js() -> String {
    let t = crate::settings::theme();
    let col = |name: &str, fallback: &str| t.get(name).cloned().unwrap_or_else(|| fallback.to_owned());
    let accent = col("accent", "#61afef");
    let fill = accent_fill(&accent);
    POINT_ON_TMPL
        .replace("__ACCENT_FILL__", &fill)
        .replace("__ACCENT__", &accent)
        .replace("__LBG__", &col("popover", "#2b2f36"))
        .replace("__LFG__", &col("foreground", "#eeeeef"))
        .replace("__LBORDER__", &col("border", "#ffffff24"))
}

/// A `rgba(...)` fill at ~14% from a `#rrggbb` hex, for the picker's wash. Falls
/// back to the default accent wash if the color can't be parsed.
fn accent_fill(hex: &str) -> String {
    let h = hex.trim_start_matches('#');
    if h.len() >= 6
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&h[0..2], 16),
            u8::from_str_radix(&h[2..4], 16),
            u8::from_str_radix(&h[4..6], 16),
        )
    {
        return format!("rgba({r},{g},{b},0.14)");
    }
    "rgba(97,175,239,0.14)".to_owned()
}

const POINT_OFF_JS: &str = "if(window.__herdrPickOff)window.__herdrPickOff();";

/// Run picker script in herdr's isolated content world: it shares the page's DOM
/// but not its JavaScript, so the page can't reach the `herdrPoint` handler.
fn eval_in_point_world(web_view: &WKWebView, js: &str) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    // SAFETY: main thread; fire-and-forget script evaluation in the main frame.
    unsafe {
        web_view.evaluateJavaScript_inFrame_inContentWorld_completionHandler(
            &NSString::from_str(js),
            None,
            &WKContentWorld::defaultClientWorld(mtm),
            None,
        );
    }
}

/// The URL that failed, pulled from the error (so we can tell this navigation's
/// failure apart from a stale cancellation).
fn failing_url(error: &NSError) -> Option<String> {
    let info = error.userInfo();
    let key = NSString::from_str("NSErrorFailingURLStringKey");
    let obj = info.objectForKey(&key)?;
    let s = obj.downcast_ref::<NSString>()?;
    Some(s.to_string())
}

/// A short, Chrome-like name for a URL-loading error code.
/// The link target of the certificate error page's "open anyway".
const PROCEED_URL: &str = "herdr-proceed:";

thread_local! {
    /// Sites (`host:port`) the person chose to open despite a certificate this Mac
    /// does not trust. Kept only while the app runs, as other browsers do.
    static TRUSTED_SITES: RefCell<std::collections::HashSet<String>> = RefCell::new(Default::default());
}

/// An opaque `SecTrustRef` target, so messages that pass one are type-checked.
#[repr(C)]
struct SecTrust {
    _private: [u8; 0],
}
// SAFETY: matches the `^{__SecTrust=}` encoding of `SecTrustRef`.
unsafe impl objc2::RefEncode for SecTrust {
    const ENCODING_REF: objc2::Encoding = objc2::Encoding::Pointer(&objc2::Encoding::Struct("__SecTrust", &[]));
}

/// The `host:port` an https address connects to, as a server-trust challenge names it.
fn tls_site(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?;
    if authority.is_empty() {
        return None;
    }
    // A bracketed IPv6 host keeps its colons; only a port after it counts.
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, p),
        _ => (authority, "443"),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    Some(format!("{}:{port}", host.to_ascii_lowercase()))
}

/// Whether a failed load was refused for its certificate: expired, not yet valid,
/// self-signed, or from an issuer this Mac does not know.
fn is_cert_error(code: isize) -> bool {
    (-1204..=-1201).contains(&code)
}

fn err_name(code: isize) -> &'static str {
    match code {
        -1000 | -1002 => "ERR_INVALID_URL",
        -1001 => "ERR_TIMED_OUT",
        -1003 => "ERR_NAME_NOT_RESOLVED",
        -1004 => "ERR_CONNECTION_REFUSED",
        -1005 | -999 => "ERR_CONNECTION_RESET",
        -1009 => "ERR_INTERNET_DISCONNECTED",
        -1200 => "ERR_SSL_PROTOCOL_ERROR",
        -1201 | -1204 => "ERR_CERT_DATE_INVALID",
        -1202 | -1203 => "ERR_CERT_AUTHORITY_INVALID",
        _ => "ERR_FAILED",
    }
}

/// The herdr-styled error page shown when a page can't load, drawn from the live
/// theme so it matches the app in light and dark. A crossed-out Lucide globe (the
/// browser's own icon) and a herdr primary button for Reload. The "proxy,
/// firewall, and DNS" line toggles a detail panel, like Chrome/Codex.
fn error_html(host: &str, code: isize) -> String {
    let err = err_name(code);
    let cert = is_cert_error(code);
    // The host comes from a URL, so escape it before interpolating into the page
    // (a malformed host like `a<b` would otherwise inject markup).
    let host = host
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    // Follow the live theme (adapts to light/dark); fall back to the dark palette
    // if a color is missing. The Reload button mirrors herdr's secondary button
    // (a `raised` fill with a faint `border`), not a heavy solid one.
    let t = crate::settings::theme();
    let col = |name: &str, fallback: &str| t.get(name).cloned().unwrap_or_else(|| fallback.to_owned());
    let bg = col("background", "#21252b");
    let fg = col("foreground", "#eeeeef");
    let muted = col("muted", "#8b919c");
    let dim = col("dim", "#5a616d");
    let accent = col("accent", "#61afef");
    let raised = col("raised", "#30343b");
    let border = col("border", "#ffffff24");
    // A certificate problem is not a connection problem: say what it is and let
    // the person open the site anyway (a local server with a self-signed
    // certificate is the usual case).
    let head = if cert {
        format!(
            r##"<h1>This connection is not private</h1>
 <p>{host} sent a certificate this Mac does not trust. It may be a local server with a self-signed certificate, or someone may be reading what you send.</p>
 <p style="margin-top:14px"><a href="{PROCEED_URL}">Open {host} anyway</a> (until herdr is closed)</p>"##
        )
    } else {
        format!(
            r##"<h1>This site can't be reached</h1>
 <p>{host} could not be loaded</p>
 <ul><li>Checking the connection</li>
 <li><a onclick="var m=document.getElementById('more');m.style.display=m.style.display==='block'?'none':'block'">Checking the proxy, firewall, and DNS configuration</a></li></ul>"##
        )
    };
    format!(
        r##"<!doctype html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>
 html,body{{margin:0;height:100%;background:{bg};color:{fg};
  font-family:-apple-system,BlinkMacSystemFont,"SF Pro Text",system-ui,sans-serif;-webkit-font-smoothing:antialiased;}}
 .wrap{{max-width:560px;margin:0 auto;padding:15vh 40px 40px;}}
 .icon{{display:block;color:{dim};margin-bottom:20px;}}
 h1{{font-size:20px;font-weight:600;letter-spacing:-.01em;margin:0 0 10px;color:{fg};}}
 p{{color:{muted};font-size:13.5px;line-height:1.5;margin:4px 0;}}
 ul{{color:{muted};font-size:13.5px;margin:12px 0 0 2px;padding-left:20px;}}
 li{{margin:5px 0;}}
 a{{color:{accent};text-decoration:none;cursor:pointer;}}
 a:hover{{text-decoration:underline;}}
 .code{{color:{dim};font-size:11.5px;margin-top:22px;letter-spacing:.3px;
  font-family:ui-monospace,SFMono-Regular,Menlo,monospace;}}
 .btn{{display:inline-flex;align-items:center;gap:7px;margin-top:22px;
  background:{raised};color:{fg};border:1px solid {border};border-radius:8px;padding:0 13px;height:32px;
  font-size:12.5px;font-weight:500;cursor:pointer;-webkit-user-select:none;user-select:none;
  transition:opacity .12s;}}
 .btn:hover{{opacity:.82;}}
 .btn svg{{width:14px;height:14px;color:{muted};}}
 #more{{display:none;margin-top:22px;}}
 #more h3{{font-size:13.5px;font-weight:600;color:{fg};margin:18px 0 4px;}}
 #more p{{margin:0;font-size:13px;}}
</style></head><body><div class="wrap">
 <svg class="icon" width="34" height="34" viewBox="0 0 24 24" fill="none" stroke="currentColor"
  stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
  <circle cx="12" cy="12" r="10"/>
  <path d="M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20"/>
  <path d="M2 12h20"/>
  <path d="m4 4 16 16"/></svg>
 {head}
 <div class="code">{err}</div>
 <button class="btn" onclick="location.reload()"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/></svg>Reload</button>
 <div id="more">
  <h3>Check your Internet connection</h3>
  <p>Check any cables and restart any routers, modems, or other network devices you may be using</p>
  <h3>Check your DNS settings</h3>
  <p>Contact your network administrator if you are not sure what this means</p>
  <h3>Allow herdr to access the network in your firewall or security settings</h3>
  <p>If herdr is already listed as an allowed app, try removing it from the list and adding it again</p>
  <h3>If you use a proxy server</h3>
  <p>Open your system network settings and check whether a proxy has been configured for the active network</p>
 </div>
</div></body></html>"##
    )
}

/// A native web page embedded in the window through GPUI's native-view API.
/// Dropping it (when the last clone of its [`NativeView`] element is gone too)
/// removes the view from the window.
pub struct WebView {
    parts: Parts,
    /// GPUI's handle to the embedded view: render it as an element to show and
    /// position the page; GPUI owns its frame, visibility, order, and focus.
    native: NativeView,
}

impl std::ops::Deref for WebView {
    type Target = Parts;
    fn deref(&self) -> &Parts {
        &self.parts
    }
}

/// A page and everything that listens to it, before GPUI shows it. A window a
/// page opens must exist the moment the page asks (inside a WebKit callback,
/// where there is no GPUI window to attach to), so it waits here until the next
/// frame turns it into a [`WebView`].
pub struct Parts {
    webview: Retained<WKWebView>,
    /// The URL last asked to load, shared with the navigation delegate so its
    /// error page can name the site and offer a retry.
    last_load: LastLoad,
    /// The URL whose error page is showing; cleared on a fresh navigation so the
    /// delegate shows the error once per navigation, not once per failure callback.
    error_for: ErrorFor,
    /// A failed load queued by the delegate for `apply_pending_error` to show.
    pending_error: PendingError,
    /// The address whose certificate error page is showing, shared with the delegate.
    cert_error: ErrorFor,
    /// An address the delegate wants loaded again, after "open anyway".
    retry: PointMsg,
    /// The latest element posted by the page's "point" picker, drained by the window.
    point_msg: PointMsg,
    /// The latest favicon data URL the page posted, drained by the window.
    favicon_msg: PointMsg,
    /// The latest find `{current,total}` the page posted, drained by the window.
    find_msg: PointMsg,
    /// The latest download lifecycle event (`download_event` JSON), drained by the window.
    download_msg: PointMsg,
    /// A URL a page asked to open in a new window/tab, drained by the window.
    new_window_msg: NewWindows,
    /// Set when the page closed its own window, drained by the window.
    closed: Rc<Cell<bool>>,
    /// The JavaScript dialog the page is waiting on.
    dialog: DialogSlot,
    dialog_fresh: Rc<Cell<bool>>,
    leaving: Leaving,
    /// Whether this is a window a page opened empty and filled in itself. WebKit
    /// reports the opener's address for it, which is not where this page lives.
    blank: Rc<Cell<bool>>,
    /// A pop-up the page tried to open and was refused, drained by the window.
    popup_msg: PointMsg,
    /// Whether this page may open windows without a click.
    popups: Cell<bool>,
    blocked_msg: PointMsg,
    /// Whether the "point" picker is active; shared with the delegate so it re-injects
    /// the picker after each navigation.
    point_on: Rc<Cell<bool>>,
    /// Kept alive so the web view's weak navigation-delegate reference stays valid.
    _nav_delegate: Retained<NavDelegate>,
    /// Kept alive so the user-content controller's script-message handler stays valid.
    _point_handler: Retained<PointHandler>,
}

impl Parts {
    /// Create a `WKWebView` and its listeners. `opened` is the configuration
    /// WebKit hands over for a window a page opened: it must be used as given
    /// (it ties the new page to its opener), except that the new page gets its own
    /// scripts and message handlers so its favicon, find results and picked
    /// elements don't land in the opener's tab.
    fn build(mtm: MainThreadMarker, opened: Option<&WKWebViewConfiguration>) -> Parts {
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0));
        // The "point" picker, favicon reporter, and finder post through this handler.
        let point_msg: PointMsg = Rc::new(RefCell::new(None));
        let favicon_msg: PointMsg = Rc::new(RefCell::new(None));
        let find_msg: PointMsg = Rc::new(RefCell::new(None));
        let popup_msg: PointMsg = Rc::new(RefCell::new(None));
        let point_handler = PointHandler::new(mtm, point_msg.clone(), favicon_msg.clone(), find_msg.clone(), popup_msg.clone());
        // SAFETY: main thread; standard WKWebView construction with a viewport
        // script so pages fit the panel width.
        let webview = unsafe {
            let config = match opened {
                Some(config) => config.retain(),
                None => WKWebViewConfiguration::new(mtm),
            };
            let user_script = |source: &str, time: WKUserScriptInjectionTime, main_frame_only: bool| {
                WKUserScript::initWithSource_injectionTime_forMainFrameOnly(WKUserScript::alloc(mtm), &NSString::from_str(source), time, main_frame_only)
            };
            let script = user_script(VIEWPORT_JS, WKUserScriptInjectionTime::AtDocumentStart, false);
            let fav_clear = user_script(FAVICON_CLEAR_JS, WKUserScriptInjectionTime::AtDocumentStart, true);
            let popup = user_script(POPUP_JS, WKUserScriptInjectionTime::AtDocumentStart, false);
            // The favicon is refreshed in didFinishNavigation (so Back/Forward
            // bfcache restores update it too), not via a document-end user script.
            let finder = user_script(FIND_JS, WKUserScriptInjectionTime::AtDocumentEnd, true);
            // Let pages go full screen (a video's full-screen button does nothing otherwise).
            // (`WKPreferences` isn't in the enabled objc2-web-kit features: send directly.)
            let prefs: Retained<NSObject> = msg_send![&config, preferences];
            let _: () = msg_send![&prefs, setElementFullscreenEnabled: true];
            // A page may open a tab only from a click or key press, as in other
            // browsers. macOS allows it any time by default, so a page that opens one
            // while loading took the active tab and added another on every restore.
            let _: () = msg_send![&prefs, setJavaScriptCanOpenWindowsAutomatically: false];
            let ucc = match opened {
                Some(_) => {
                    let ucc = WKUserContentController::new(mtm);
                    config.setUserContentController(&ucc);
                    ucc
                }
                None => config.userContentController(),
            };
            ucc.addUserScript(&script);
            ucc.addUserScript(&fav_clear);
            ucc.addUserScript(&popup);
            ucc.addUserScript(&finder);
            let handler = ProtocolObject::from_ref(&*point_handler);
            // The picker runs in herdr's own content world, so only its script can
            // post a picked element: the page's scripts can't see this handler.
            ucc.addScriptMessageHandler_contentWorld_name(handler, &WKContentWorld::defaultClientWorld(mtm), &NSString::from_str("herdrPoint"));
            ucc.addScriptMessageHandler_name(handler, &NSString::from_str("herdrFavicon"));
            ucc.addScriptMessageHandler_name(handler, &NSString::from_str("herdrFind"));
            ucc.addScriptMessageHandler_name(handler, &NSString::from_str("herdrPopup"));
            WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &config)
        };
        // Present as desktop Safari, the browser this engine really is, so sites
        // serve their modern, responsive layout. Claiming Chrome on WebKit makes
        // Google answer searches with its "I'm not a robot" page. Also enable
        // two-finger back/forward swipes and the Web Inspector (Develop menu /
        // right-click → Inspect Element).
        unsafe {
            let ua = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.6 Safari/605.1.15";
            webview.setCustomUserAgent(Some(&NSString::from_str(ua)));
            webview.setAllowsBackForwardNavigationGestures(true);
            webview.setInspectable(true);
        }
        // Replace failed loads with a readable error page (network down, bad
        // host, etc.). The delegate is retained by `Parts`; the web view holds
        // only a weak reference. The same object is the UI delegate (new windows,
        // JS dialogs, file pickers).
        let last_load: LastLoad = Rc::new(RefCell::new(None));
        let error_for: ErrorFor = Rc::new(RefCell::new(None));
        let pending_error: PendingError = Rc::new(RefCell::new(None));
        let cert_error: ErrorFor = Rc::new(RefCell::new(None));
        let retry: PointMsg = Rc::new(RefCell::new(None));
        let download_msg: PointMsg = Rc::new(RefCell::new(None));
        let new_window_msg: NewWindows = Rc::new(RefCell::new(Vec::new()));
        let closed: Rc<Cell<bool>> = Rc::new(Cell::new(false));
        let dialog: DialogSlot = Rc::new(RefCell::new(None));
        let dialog_fresh: Rc<Cell<bool>> = Rc::new(Cell::new(false));
        let leaving: Leaving = Rc::new(Cell::new(None));
        let blank: Rc<Cell<bool>> = Rc::new(Cell::new(false));
        let blocked_msg: PointMsg = Rc::new(RefCell::new(None));
        let point_on: Rc<Cell<bool>> = Rc::new(Cell::new(false));
        let nav_delegate = NavDelegate::new(
            mtm, last_load.clone(), error_for.clone(), pending_error.clone(), cert_error.clone(), retry.clone(), download_msg.clone(),
            new_window_msg.clone(), closed.clone(), dialog.clone(), dialog_fresh.clone(), leaving.clone(), blank.clone(), blocked_msg.clone(), point_on.clone(),
        );
        unsafe {
            webview.setNavigationDelegate(Some(ProtocolObject::from_ref(&*nav_delegate)));
            webview.setUIDelegate(Some(ProtocolObject::from_ref(&*nav_delegate)));
        }
        Parts {
            webview,
            last_load,
            error_for,
            pending_error,
            cert_error,
            retry,
            point_msg,
            favicon_msg,
            find_msg,
            download_msg,
            new_window_msg,
            closed,
            dialog,
            dialog_fresh,
            leaving,
            blank,
            popup_msg,
            popups: Cell::new(false),
            blocked_msg,
            point_on,
            _nav_delegate: nav_delegate,
            _point_handler: point_handler,
        }
    }
}

impl WebView {
    /// Create a `WKWebView`, hand it to GPUI as a native view, and load `url`.
    /// Returns `None` off the main thread or where native views aren't supported.
    pub fn new(window: &mut Window, cx: &mut App, url: &str) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let view = Self::adopt(Parts::build(mtm, None), window, cx)?;
        view.load(url);
        Some(view)
    }

    /// Show a window a page opened. WebKit loads its address itself.
    pub fn adopt(parts: Parts, window: &mut Window, cx: &mut App) -> Option<Self> {
        // Hand the view to GPUI. It must have no superview yet; GPUI retains it,
        // reparents it, and from here on owns its frame, visibility, and order.
        let ptr = NonNull::new(Retained::as_ptr(&parts.webview) as *mut c_void)?;
        // SAFETY: `ptr` is a live `NSView` (a `WKWebView`) with no superview.
        let native = unsafe { NativeView::new(ptr, window, cx).ok()? };
        Some(WebView { parts, native })
    }

    /// The element that shows and positions the page. Render it where the page
    /// should appear; GPUI moves the native view to match and hides it otherwise.
    pub fn element(&self) -> NativeView {
        self.native.clone()
    }

    /// The page's title, for a tab label. `None` when the page has no title yet.
    pub fn title(&self) -> Option<String> {
        // SAFETY: main thread; plain property read.
        let t = unsafe { self.webview.title() }?.to_string();
        if t.trim().is_empty() { None } else { Some(t) }
    }

    /// The page's current URL (reflecting link clicks and redirects), for the
    /// address bar. `None` for a blank page, and for a window a page opened empty.
    pub fn current_url(&self) -> Option<String> {
        if self.blank.get() {
            return None;
        }
        // SAFETY: main thread; plain property reads.
        unsafe {
            let url = self.webview.URL()?;
            let s = url.absoluteString()?;
            let s = s.to_string();
            if s.is_empty() || s == "about:blank" {
                None
            } else {
                Some(s)
            }
        }
    }

    /// Whether this is a window a page opened empty and filled in itself: it has
    /// no address to come back to after a restart.
    pub fn is_blank_window(&self) -> bool {
        self.blank.get()
    }

    /// Whether there's a history entry to go back to (for a toolbar button).
    pub fn can_back(&self) -> bool {
        // SAFETY: main thread; a plain property read.
        unsafe { self.webview.canGoBack() }
    }

    /// Whether there's a history entry to go forward to (for a toolbar button).
    pub fn can_forward(&self) -> bool {
        // SAFETY: main thread; a plain property read.
        unsafe { self.webview.canGoForward() }
    }

    /// Go back one entry in the page's history (no-op if there is none).
    pub fn back(&self) {
        if !self.can_back() {
            return;
        }
        self.leave();
        self.error_for.replace(None);
        // SAFETY: main thread; returns None (ignored) when there's no entry.
        unsafe {
            let _ = self.webview.goBack();
        }
    }

    /// Go forward one entry in the page's history (no-op if there is none).
    pub fn forward(&self) {
        if !self.can_forward() {
            return;
        }
        self.leave();
        self.error_for.replace(None);
        // SAFETY: main thread; returns None (ignored) when there's no entry.
        unsafe {
            let _ = self.webview.goForward();
        }
    }

    /// Reload the current page.
    pub fn reload(&self) {
        self.leave();
        self.error_for.replace(None);
        // SAFETY: main thread.
        unsafe {
            let _ = self.webview.reload();
        }
    }

    /// Reload the page end-to-end, bypassing the cache (⌘⇧R).
    pub fn hard_reload(&self) {
        self.leave();
        self.error_for.replace(None);
        // SAFETY: main thread.
        unsafe {
            let _ = self.webview.reloadFromOrigin();
        }
    }

    /// Stop the current load (the reload button becomes a stop button while loading).
    pub fn stop(&self) {
        // SAFETY: main thread.
        unsafe { self.webview.stopLoading() }
    }

    /// Whether a navigation is in progress (drives the loading bar).
    pub fn is_loading(&self) -> bool {
        // SAFETY: main thread; property read.
        unsafe { self.webview.isLoading() }
    }

    /// Estimated load progress in 0.0..=1.0.
    pub fn loading_progress(&self) -> f64 {
        // SAFETY: main thread; property read.
        unsafe { self.webview.estimatedProgress() }
    }

    /// Whether the pane is showing a built-in error page (or one is queued). Tools
    /// that act on real page content, like the element picker, disable here —
    /// there's nothing on the error page worth pointing at. Cleared by the next
    /// `load`/`back`/`forward`/`reload`.
    pub fn is_error_showing(&self) -> bool {
        self.error_for.borrow().is_some()
    }

    /// Take the latest favicon data URL the page posted, if any.
    pub fn take_favicon(&self) -> Option<String> {
        self.favicon_msg.borrow_mut().take()
    }

    /// The current page zoom factor (1.0 = 100%).
    pub fn zoom(&self) -> f64 {
        // SAFETY: main thread.
        unsafe { self.webview.pageZoom() }
    }

    /// Set the page zoom factor, clamped to a sane range.
    pub fn set_zoom(&self, factor: f64) {
        let factor = factor.clamp(0.25, 5.0);
        // SAFETY: main thread.
        unsafe { self.webview.setPageZoom(factor) }
    }

    /// Clear this browser's cookies, caches, and local storage (all origins).
    pub fn clear_data(&self) {
        let Some(mtm) = MainThreadMarker::new() else { return };
        // SAFETY: main thread.
        unsafe {
            let store = objc2_web_kit::WKWebsiteDataStore::defaultDataStore(mtm);
            let types = objc2_web_kit::WKWebsiteDataStore::allWebsiteDataTypes(mtm);
            let since = objc2_foundation::NSDate::distantPast();
            let done = block2::RcBlock::new(|| {});
            store.removeDataOfTypes_modifiedSince_completionHandler(&types, &since, &done);
        }
    }

    /// Find `query` on the page: highlight all matches, step to the next/previous
    /// one, and report `{current,total}` back to the `herdrFind` handler. Uses the
    /// injected JS finder (native `findString` can't report a match count).
    pub fn find(&self, query: &str, backwards: bool) {
        let q = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".into());
        let dir = if backwards { "prev" } else { "next" };
        self.eval(&format!("window.__herdrFind&&window.__herdrFind({q},\"{dir}\")"));
    }

    /// Search for `query` and highlight its first match without advancing — for
    /// live find as the person types (Enter then steps through with `find`).
    pub fn find_from_start(&self, query: &str) {
        let q = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".into());
        self.eval(&format!("window.__herdrFind&&window.__herdrFind({q},\"start\")"));
    }

    /// Clear the find highlights (when the find bar closes).
    pub fn find_clear(&self) {
        self.eval("window.__herdrFind&&window.__herdrFind(\"\",\"clear\")");
    }

    /// Take the latest `{current,total}` the find JS reported, if any.
    pub fn take_find(&self) -> Option<String> {
        self.find_msg.borrow_mut().take()
    }

    /// Take the latest download lifecycle event (`download_event` JSON), if any.
    pub fn take_download(&self) -> Option<String> {
        self.download_msg.borrow_mut().take()
    }

    /// Take a page navigation the allow-list cancelled, if any.
    pub fn take_blocked(&self) -> Option<String> {
        self.blocked_msg.borrow_mut().take()
    }

    /// Take the windows a page asked to open, if any.
    pub fn take_new_windows(&self) -> Vec<NewWindow> {
        std::mem::take(&mut *self.new_window_msg.borrow_mut())
    }

    /// Whether the page closed its own window since the last call.
    pub fn take_closed(&self) -> bool {
        self.closed.replace(false)
    }

    /// Take the address of a pop-up the page tried to open and was refused, if any.
    pub fn take_popup_blocked(&self) -> Option<String> {
        self.popup_msg.borrow_mut().take()
    }

    /// Let this page open windows without a click, or not.
    pub fn set_popups_allowed(&self, on: bool) {
        if self.popups.replace(on) == on {
            return;
        }
        // SAFETY: main thread; the view's preferences object is live and shared
        // with the view, so the change applies to the page already loaded.
        unsafe {
            let config = self.webview.configuration();
            let prefs: Retained<NSObject> = msg_send![&config, preferences];
            let _: () = msg_send![&prefs, setJavaScriptCanOpenWindowsAutomatically: on];
        }
    }

    /// The JavaScript dialog the page is waiting on: its kind, message, and (for a
    /// prompt) the suggested answer.
    pub fn dialog(&self) -> Option<(DialogKind, String, String)> {
        self.dialog.borrow().as_ref().map(|d| (d.kind(), d.message.clone(), d.default.clone()))
    }

    /// Whether a dialog arrived that the window has not noticed yet.
    pub fn take_dialog_fresh(&self) -> bool {
        self.dialog_fresh.replace(false)
    }

    /// The person is sending the page elsewhere. A page waiting on a dialog can't
    /// navigate, so the dialog is answered "cancel", and so are any more it raises
    /// before the new page arrives.
    fn leave(&self) {
        self.leaving.set(Some(std::time::Instant::now()));
        self.answer_dialog(false, None, None);
    }

    /// Answer the waiting dialog and let the page continue. `text` is a prompt's
    /// answer or the user name; `secret` is the password.
    pub fn answer_dialog(&self, ok: bool, text: Option<&str>, secret: Option<&str>) {
        // Out of the slot first: the page may ask again before `finish` returns.
        let dialog = self.dialog.borrow_mut().take();
        if let Some(mut dialog) = dialog {
            dialog.finish(ok, text, secret);
        }
    }

    /// Whether a download is currently in progress.
    pub fn is_downloading(&self) -> bool {
        self._nav_delegate.ivars().download_dest.borrow().is_some()
    }

    /// Whether anything is waiting for the window to render (loading, a download, or
    /// a message the injected JS / delegates posted). Lets a light poll re-render
    /// only when there's work, so spontaneous events (favicons, new-window links)
    /// aren't stuck until the next unrelated frame.
    pub fn has_pending(&self) -> bool {
        self.is_loading()
            || self.is_downloading()
            || self.point_msg.borrow().is_some()
            || self.favicon_msg.borrow().is_some()
            || self.find_msg.borrow().is_some()
            || self.download_msg.borrow().is_some()
            || !self.new_window_msg.borrow().is_empty()
            || self.closed.get()
            || self.dialog_fresh.get()
            || self.popup_msg.borrow().is_some()
            || self.blocked_msg.borrow().is_some()
            || self.retry.borrow().is_some()
    }

    /// Capture the visible page as a PNG and save it; returns the saved path.
    pub fn screenshot(&self) -> Option<std::path::PathBuf> {
        let dir = dirs_downloads();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let path = dir.join(format!("herdr-screenshot-{stamp}.png"));
        let out = path.clone();
        // SAFETY: main thread. The snapshot completes asynchronously; encode to PNG
        // in the handler and write it to disk.
        unsafe {
            let done = block2::RcBlock::new(move |image: *mut objc2_app_kit::NSImage, _err: *mut NSError| {
                let Some(image) = (!image.is_null()).then(|| &*image) else { return };
                let Some(tiff) = image.TIFFRepresentation() else { return };
                let Some(rep) = objc2_app_kit::NSBitmapImageRep::imageRepWithData(&tiff) else { return };
                let props = objc2_foundation::NSDictionary::new();
                let Some(png) = rep.representationUsingType_properties(objc2_app_kit::NSBitmapImageFileType::PNG, &props) else { return };
                let url = objc2_foundation::NSURL::fileURLWithPath(&NSString::from_str(&out.to_string_lossy()));
                let _ = png.writeToURL_atomically(&url, true);
            });
            self.webview.takeSnapshotWithConfiguration_completionHandler(None, &done);
        }
        Some(path)
    }

    /// Turn the page's "point at an element" picker on or off.
    pub fn set_point_mode(&self, on: bool) {
        self.point_on.set(on);
        self.point_msg.borrow_mut().take();
        let js = if on { point_on_js() } else { POINT_OFF_JS.to_owned() };
        eval_in_point_world(&self.webview, &js);
    }

    /// Whether the picker has posted an element that was not taken yet.
    pub fn has_point_message(&self) -> bool {
        self.point_msg.borrow().is_some()
    }

    /// Take the most recent element the picker posted, if any.
    pub fn take_point_message(&self) -> Option<String> {
        self.point_msg.borrow_mut().take()
    }

    fn eval(&self, js: &str) {
        // SAFETY: main thread; fire-and-forget script evaluation.
        unsafe {
            self.webview.evaluateJavaScript_completionHandler(&NSString::from_str(js), None);
        }
    }

    /// If a load failed, show its error page now (called from the render loop, so
    /// it runs outside WKWebView's failure callback where a load is ignored).
    /// Returns true if an error page was loaded. The error URL is the page's base
    /// URL, so its Reload button retries the origin.
    pub fn apply_pending_error(&self) -> bool {
        // "Open anyway" on a certificate error page: load the address again, now
        // that its site is trusted (not from inside the link's own callback).
        if let Some(url) = self.retry.borrow_mut().take() {
            self.load(&url);
            return false;
        }
        let Some((url, code)) = self.pending_error.borrow_mut().take() else {
            return false;
        };
        self.cert_error.replace(is_cert_error(code).then(|| url.clone()));
        let host = {
            let after = url.split_once("://").map_or(url.as_str(), |(_, r)| r);
            let h = after.split(['/', '?', '#']).next().unwrap_or(after);
            if h.is_empty() { "This site".to_owned() } else { h.to_owned() }
        };
        let html = error_html(&host, code);
        // SAFETY: main thread. `loadSimulatedRequest` commits the error page as a
        // proper history entry for the failed URL (unlike `loadHTMLString`, which
        // corrupts the back/forward list), and its Reload retries that URL.
        unsafe {
            let s = NSString::from_str(&html);
            match NSURL::URLWithString(&NSString::from_str(&url)) {
                Some(nsurl) => {
                    let req = NSURLRequest::requestWithURL(&nsurl);
                    let _ = self.webview.loadSimulatedRequest_responseHTMLString(&req, &s);
                }
                // An address that isn't a URL at all has nothing to retry: just show the page.
                None => {
                    let _ = self.webview.loadHTMLString_baseURL(&s, None);
                }
            }
        }
        true
    }

    /// Navigate to `url`.
    pub fn load(&self, url: &str) {
        self.leave();
        self.blank.set(false);
        *self.last_load.borrow_mut() = Some(url.to_owned());
        self.error_for.replace(None);
        self.pending_error.replace(None);
        let s = NSString::from_str(url);
        // SAFETY: main thread; URL may be rejected (returns None) for bad input.
        unsafe {
            match NSURL::URLWithString(&s) {
                Some(nsurl) => {
                    let req = NSURLRequest::requestWithURL(&nsurl);
                    let _ = self.webview.loadRequest(&req);
                }
                // Not a URL (e.g. a port that isn't a number): say so instead of
                // leaving a blank page. NSURLErrorBadURL.
                None => {
                    self.error_for.replace(Some(url.to_owned()));
                    self.pending_error.replace(Some((url.to_owned(), -1000)));
                }
            }
        }
    }
}
