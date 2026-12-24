//! The question to the person at a machine before someone else sees or controls its
//! screen: remote support (idn-node.md §N.48.3) and remote control over IDN (R.25,
//! idn-extensions.md §E.25) ask the same way, unless the site's unattended setting
//! ([`idn_open_protocol::remote::UNATTENDED_OPTION`]) is on. Allow or refuse; no answer in
//! the time given refuses. Windows: a message box on the desktop the asking process runs
//! on (the user's, or the login screen); Linux: `zenity --question --no-markup` in the
//! user's session; elsewhere, or with no way to show it, refused with the reason.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long the person has to answer.
pub const ASK_WAIT: Duration = Duration::from_secs(60);

/// The answer's callback: allowed, and why not when refused (empty: the person refused).
type Answer = Box<dyn FnOnce(bool, String) + Send>;

/// A name to show: no control characters, at most 64 characters.
fn shown(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(64).collect()
}

/// The question's title and text for a remote-support screen session.
pub fn remote_text(user: &str, control: bool) -> (&'static str, String) {
    (
        "IDN remote support",
        format!(
            "{} (remote support) asks to {} this computer's screen.\n\nAllow it?",
            shown(user),
            if control { "see and control" } else { "see" }
        ),
    )
}

/// The question's title and text for remote control over IDN (R.25): `viewer` the
/// receiver that sent keyboard and mouse.
pub fn control_text(viewer: &str) -> (&'static str, String) {
    (
        "IDN remote control",
        format!(
            "{} asks to control this computer's screen with its keyboard and mouse.\n\nAllow it?",
            shown(viewer)
        ),
    )
}

/// A question on the screen; [`Question::close`] takes it off (refused).
pub struct Question {
    /// Answered (or taken off).
    done: Arc<AtomicBool>,
    /// Taken off by the asker (its wait ended): answered "no answer".
    closing: Arc<AtomicBool>,
    #[cfg(windows)]
    title: Vec<u16>,
    #[cfg(target_os = "linux")]
    child: Arc<std::sync::Mutex<Option<std::process::Child>>>,
}

/// Calls `answer` once: the first of the person, the wait running out, or a close.
fn once(answer: Answer, done: Arc<AtomicBool>) -> impl FnOnce(bool, String) + Send {
    move |allow, why| {
        if !done.swap(true, Ordering::SeqCst) {
            answer(allow, why);
        }
    }
}

/// The refusal when the question can't be shown.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
const NOT_SHOWN: &str = "the question couldn't be shown on this machine's screen";

fn no_answer(wait: Duration) -> String {
    format!(
        "no answer from the person at the machine in {} s",
        wait.as_secs()
    )
}

impl Question {
    /// Shows `text` under `title` ([`remote_text`], [`control_text`]) and calls
    /// `answer` with the person's choice, or with a refusal when nobody answers within
    /// `wait` or it can't be shown.
    pub fn ask(
        (title, text): (&str, String),
        wait: Duration,
        answer: impl FnOnce(bool, String) + Send + 'static,
    ) -> Question {
        let done = Arc::new(AtomicBool::new(false));
        let closing = Arc::new(AtomicBool::new(false));
        let answer = once(Box::new(answer), done.clone());
        imp::ask(title, &text, wait, answer, done, closing)
    }

    /// Still on the screen, unanswered.
    pub fn open(&self) -> bool {
        !self.done.load(Ordering::SeqCst)
    }

    /// Takes it off the screen (counted as no answer).
    pub fn close(self) {
        self.closing.store(true, Ordering::SeqCst);
        imp::close(&self);
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use idn_common::sync::LockOk as _;
    use idn_common::win::wide;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, IDNO, IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_SETFOREGROUND, MB_SYSTEMMODAL,
        MB_TOPMOST, MB_YESNO, MessageBoxW, PostMessageW, WM_COMMAND,
    };

    pub(super) fn ask(
        title: &str,
        text: &str,
        wait: Duration,
        answer: impl FnOnce(bool, String) + Send + 'static,
        done: Arc<AtomicBool>,
        closing: Arc<AtomicBool>,
    ) -> Question {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        // A title of its own: how the box is found to take it off.
        let title = wide(&format!("{title} ({})", N.fetch_add(1, Ordering::Relaxed)));
        let body = wide(text);
        let q = Question {
            done: done.clone(),
            closing: closing.clone(),
            title: title.clone(),
        };
        let timed_out = Arc::new(AtomicBool::new(false));
        {
            let (title, done, timed_out) = (title.clone(), done.clone(), timed_out.clone());
            let _ = std::thread::Builder::new()
                .name("idn-ask-timer".into())
                .spawn(move || {
                    let end = std::time::Instant::now() + wait;
                    while std::time::Instant::now() < end {
                        if done.load(Ordering::SeqCst) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    timed_out.store(true, Ordering::SeqCst);
                    press_no(&title);
                });
        }
        // Kept here too: a box that can't be shown (no thread for it) is still answered,
        // refused.
        let answer = Arc::new(std::sync::Mutex::new(Some(answer)));
        let for_box = answer.clone();
        let r = std::thread::Builder::new()
            .name("idn-ask".into())
            .spawn(move || {
                let Some(answer) = for_box.lock_ok().take() else {
                    return;
                };
                // SAFETY: NUL-terminated strings alive for the call; no owner window.
                let r = unsafe {
                    MessageBoxW(
                        std::ptr::null_mut(),
                        body.as_ptr(),
                        title.as_ptr(),
                        MB_YESNO
                            | MB_ICONQUESTION
                            | MB_DEFBUTTON2
                            | MB_TOPMOST
                            | MB_SETFOREGROUND
                            | MB_SYSTEMMODAL,
                    )
                };
                if r == IDYES
                    && !timed_out.load(Ordering::SeqCst)
                    && !closing.load(Ordering::SeqCst)
                {
                    answer(true, String::new());
                } else if timed_out.load(Ordering::SeqCst) || closing.load(Ordering::SeqCst) {
                    answer(false, no_answer(wait));
                } else if r == 0 {
                    answer(
                        false,
                        "the question couldn't be shown on this machine's screen".into(),
                    );
                } else {
                    answer(false, String::new());
                }
            });
        if r.is_err()
            && let Some(answer) = answer.lock_ok().take()
        {
            answer(false, NOT_SHOWN.into());
        }
        q
    }

    /// Presses the box's No (a Yes/No box has no close of its own), once it is found.
    fn press_no(title: &[u16]) {
        let class = wide("#32770");
        for _ in 0..20 {
            // SAFETY: NUL-terminated strings alive for the call.
            let h = unsafe { FindWindowW(class.as_ptr(), title.as_ptr()) };
            if !h.is_null() {
                // SAFETY: a window found just now; posting to a closed one just fails.
                unsafe { PostMessageW(h, WM_COMMAND, IDNO as usize, 0) };
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub(super) fn close(q: &Question) {
        if !q.done.load(Ordering::SeqCst) {
            press_no(&q.title);
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use idn_common::sync::LockOk as _;

    pub(super) fn ask(
        title: &str,
        text: &str,
        wait: Duration,
        answer: impl FnOnce(bool, String) + Send + 'static,
        done: Arc<AtomicBool>,
        closing: Arc<AtomicBool>,
    ) -> Question {
        let child = Arc::new(std::sync::Mutex::new(None));
        let q = Question {
            done,
            closing: closing.clone(),
            child: child.clone(),
        };
        let spawned = std::process::Command::new("zenity")
            .args([
                "--question",
                // The text as typed: the operator's name is the Site Manager's user's,
                // not markup for the dialog.
                "--no-markup",
                &format!("--title={title}"),
                "--ok-label=Allow",
                "--cancel-label=Refuse",
                &format!("--timeout={}", wait.as_secs().max(1)),
                &format!("--text={text}"),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(c) => {
                *child.lock_ok() = Some(c);
                // Kept here too: with no thread to wait for the box, it is taken off and
                // the question refused, not left unanswered.
                let answer = Arc::new(std::sync::Mutex::new(Some(answer)));
                let for_waiter = answer.clone();
                let waiter = std::thread::Builder::new()
                    .name("idn-ask".into())
                    .spawn(move || {
                        let code = loop {
                            let mut g = child.lock_ok();
                            let Some(c) = g.as_mut() else { break None };
                            match c.try_wait() {
                                Ok(Some(st)) => break st.code(),
                                Ok(None) => {}
                                Err(_) => break None,
                            }
                            drop(g);
                            std::thread::sleep(Duration::from_millis(200));
                        };
                        let Some(answer) = for_waiter.lock_ok().take() else {
                            return;
                        };
                        if closing.load(Ordering::SeqCst) {
                            answer(false, no_answer(wait));
                            return;
                        }
                        match code {
                            Some(0) => answer(true, String::new()),
                            // zenity's code for its timeout.
                            Some(5) => answer(false, no_answer(wait)),
                            Some(1) => answer(false, String::new()),
                            _ => answer(
                                false,
                                "the question couldn't be shown on this machine's screen".into(),
                            ),
                        }
                    });
                if waiter.is_err() {
                    if let Some(mut c) = q.child.lock_ok().take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    if let Some(answer) = answer.lock_ok().take() {
                        answer(false, NOT_SHOWN.into());
                    }
                }
            }
            Err(e) => answer(
                false,
                format!("this machine can't ask the person at it (zenity: {e})"),
            ),
        }
        q
    }

    pub(super) fn close(q: &Question) {
        if let Some(c) = q.child.lock_ok().as_mut() {
            let _ = c.kill();
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::*;

    pub(super) fn ask(
        _title: &str,
        _text: &str,
        _wait: Duration,
        answer: impl FnOnce(bool, String) + Send + 'static,
        done: Arc<AtomicBool>,
        closing: Arc<AtomicBool>,
    ) -> Question {
        answer(
            false,
            "this machine can't ask the person at it on this system".into(),
        );
        Question { done, closing }
    }

    pub(super) fn close(_q: &Question) {}
}
