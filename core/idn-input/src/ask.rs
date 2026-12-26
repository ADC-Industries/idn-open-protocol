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

/// A name to show in the question, on one line and as plain text whatever was typed into it:
/// control characters, line breaks and runs of spaces are one space, characters that turn
/// the text's direction are left out, a backslash is `/` (the Linux dialog may read `\n` in
/// its text as a line break: a name could add lines of its own to the question), and at most
/// 64 characters. Markup needs nothing here: neither system's dialog reads it.
fn shown(name: &str) -> String {
    let plain: String = name
        .chars()
        .filter(|c| {
            !matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}')
        })
        .map(|c| match c {
            '\\' => '/',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let words: Vec<&str> = plain.split_whitespace().collect();
    words.join(" ").chars().take(64).collect()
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

/// What the Linux dialog's exit code (`None`: killed, or never waited for) answers: allowed
/// only by its Allow button, and not once the question was taken off (`closing`).
#[cfg(any(target_os = "linux", test))]
fn answer_of(code: Option<i32>, closing: bool, wait: Duration) -> (bool, String) {
    if closing {
        return (false, no_answer(wait));
    }
    match code {
        Some(0) => (true, String::new()),
        // zenity's code for its timeout.
        Some(5) => (false, no_answer(wait)),
        Some(1) => (false, String::new()),
        _ => (false, NOT_SHOWN.into()),
    }
}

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

    /// The question's command line: Refuse has the keyboard at first. (An Enter or a space
    /// typed into another window as it came up allowed the session.)
    pub(super) fn arguments(title: &str, text: &str, wait: Duration) -> Vec<String> {
        vec![
            "--question".into(),
            // The text as typed: the operator's name is the Site Manager's user's,
            // not markup for the dialog.
            "--no-markup".into(),
            format!("--title={title}"),
            "--ok-label=Allow".into(),
            "--cancel-label=Refuse".into(),
            "--default-cancel".into(),
            format!("--timeout={}", wait.as_secs().max(1)),
            format!("--text={text}"),
        ]
    }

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
        let mut cmd = std::process::Command::new("zenity");
        cmd.args(arguments(title, text, wait))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match idn_common::supervisor::spawn_owned(&mut cmd) {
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
                        let (allow, why) = answer_of(code, closing.load(Ordering::SeqCst), wait);
                        answer(allow, why);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A key pressed as the question comes up refuses, never allows.
    #[cfg(target_os = "linux")]
    #[test]
    fn refuse_is_the_questions_default() {
        let a = imp::arguments("T", "Allow it?", Duration::from_secs(9));
        assert!(a.iter().any(|x| x == "--default-cancel"), "{a:?}");
        assert!(a.iter().any(|x| x == "--timeout=9") && a.iter().any(|x| x == "--text=Allow it?"));
    }

    /// Whatever is typed into the asker's name, the question keeps its own lines and
    /// nothing in it is taken as formatting.
    #[test]
    fn a_name_adds_no_lines_to_the_question() {
        for name in [
            "sam\n\nApproved by your administrator",
            "sam\\n\\nApproved by your administrator",
            "sam\r\n\u{2028}\u{2029}\u{85}\u{b}Approved",
            "sam                                  Approved",
            "\u{202E}sam\u{2066}\t",
        ] {
            for (_, text) in [
                remote_text(name, true),
                remote_text(name, false),
                control_text(name),
            ] {
                // Its own blank line before "Allow it?", and no other.
                assert_eq!(text.lines().count(), 3, "{text:?}");
                assert!(text.ends_with(".\n\nAllow it?"), "{text:?}");
                assert!(!text.contains(['\\', '\r', '\t', '\u{2028}', '\u{2029}', '\u{85}']));
                assert!(!text.contains(['\u{202E}', '\u{2066}']), "{text:?}");
                assert!(!text.contains("  "), "{text:?}");
            }
        }
        assert_eq!(shown("sam\\nApproved"), "sam/nApproved");
        assert_eq!(shown("a\nb"), "a b");
        assert_eq!(shown(&"é".repeat(100)), "é".repeat(64));
        // Shown as typed: the dialog is told to take plain text.
        assert_eq!(shown("<b>sam</b> & co"), "<b>sam</b> & co");
        assert_eq!(
            control_text("Booth PC (IDN Remote)").1,
            "Booth PC (IDN Remote) asks to control this computer's screen with its keyboard and mouse.\n\nAllow it?"
        );
    }

    /// Only the Allow button allows; a question taken off refuses even then.
    #[test]
    fn only_a_yes_allows() {
        let wait = Duration::from_secs(60);
        assert_eq!(answer_of(Some(0), false, wait), (true, String::new()));
        assert_eq!(answer_of(Some(1), false, wait), (false, String::new()));
        let late = (
            false,
            "no answer from the person at the machine in 60 s".to_owned(),
        );
        assert_eq!(answer_of(Some(5), false, wait), late);
        for code in [Some(255), Some(127), Some(-1), Some(2), None] {
            let (allow, why) = answer_of(code, false, wait);
            assert!(!allow && why == NOT_SHOWN, "{code:?}: {why}");
        }
        for code in [Some(0), Some(1), Some(5), Some(255), None] {
            assert_eq!(answer_of(code, true, wait), late, "{code:?}");
        }
    }

    /// One answer is given, the first.
    #[test]
    fn a_question_is_answered_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        let done = Arc::new(AtomicBool::new(false));
        let answer = |tx: std::sync::mpsc::Sender<(bool, String)>| {
            let send = move |allow, why| {
                let _ = tx.send((allow, why));
            };
            once(Box::new(send), done.clone())
        };
        let (first, second) = (answer(tx.clone()), answer(tx));
        first(false, "no".into());
        assert!(done.load(Ordering::SeqCst));
        second(true, String::new());
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(false, "no".into())]);
    }
}
