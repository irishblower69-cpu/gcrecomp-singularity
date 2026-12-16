//! Background jobs: one task at a time, with a shared log, progress and cancel.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type JobResult = Result<String, String>;

#[derive(Default)]
struct Inner {
    title: Mutex<String>,
    log: Mutex<Vec<String>>,
    progress: Mutex<Option<(f32, String)>>,
    running: AtomicBool,
    cancel: AtomicBool,
    result: Mutex<Option<JobResult>>,
    /// Set when a job finishes; the UI clears it after refreshing.
    finished: AtomicBool,
    /// Also print log lines to stdout (--cli mode).
    echo: AtomicBool,
    /// Also print log lines to stderr (--cli debug, whose stdout is JSON).
    echo_err: AtomicBool,
}

/// Handle shared by the UI and the worker thread.
#[derive(Clone, Default)]
pub struct Ctx(Arc<Inner>);

impl Ctx {
    pub fn log(&self, line: impl Into<String>) {
        let line = strip_ansi(&line.into());
        if self.0.echo.load(Ordering::Relaxed) {
            println!("{line}");
        }
        if self.0.echo_err.load(Ordering::Relaxed) {
            eprintln!("{line}");
        }
        let mut log = self.0.log.lock().unwrap();
        log.push(line);
        if log.len() > 20_000 {
            log.drain(..5_000);
        }
    }

    pub fn progress(&self, frac: f32, what: impl Into<String>) {
        *self.0.progress.lock().unwrap() = Some((frac.clamp(0.0, 1.0), what.into()));
    }

    pub fn clear_progress(&self) {
        *self.0.progress.lock().unwrap() = None;
    }

    pub fn echo(&self) {
        self.0.echo.store(true, Ordering::Relaxed);
    }

    pub fn echo_stderr(&self) {
        self.0.echo_err.store(true, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.0.cancel.load(Ordering::Relaxed)
    }

    pub fn check(&self) -> Result<(), String> {
        if self.cancelled() {
            Err("Cancelled".into())
        } else {
            Ok(())
        }
    }

    pub fn running(&self) -> bool {
        self.0.running.load(Ordering::Relaxed)
    }

    pub fn request_cancel(&self) {
        self.0.cancel.store(true, Ordering::Relaxed);
    }

    pub fn title(&self) -> String {
        self.0.title.lock().unwrap().clone()
    }

    pub fn get_progress(&self) -> Option<(f32, String)> {
        self.0.progress.lock().unwrap().clone()
    }

    pub fn result(&self) -> Option<JobResult> {
        self.0.result.lock().unwrap().clone()
    }

    pub fn take_finished(&self) -> bool {
        self.0.finished.swap(false, Ordering::Relaxed)
    }

    pub fn with_log<R>(&self, f: impl FnOnce(&[String]) -> R) -> R {
        f(&self.0.log.lock().unwrap())
    }

    pub fn clear_log(&self) {
        self.0.log.lock().unwrap().clear();
    }

    /// Start `job` on a worker thread. Returns false if another job is running.
    pub fn start(
        &self,
        title: &str,
        repaint: eframe::egui::Context,
        job: impl FnOnce(&Ctx) -> JobResult + Send + 'static,
    ) -> bool {
        if self.0.running.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.0.cancel.store(false, Ordering::Relaxed);
        *self.0.title.lock().unwrap() = title.to_string();
        *self.0.result.lock().unwrap() = None;
        self.clear_progress();
        self.log(format!("==== {title} ===="));
        let me = self.clone();
        std::thread::spawn(move || {
            // Repaint a few times a second while the job runs.
            let ticker = {
                let me = me.clone();
                let repaint = repaint.clone();
                std::thread::spawn(move || {
                    while me.running() {
                        repaint.request_repaint();
                        std::thread::sleep(Duration::from_millis(250));
                    }
                })
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&me)))
                .unwrap_or_else(|_| Err("internal error (panic)".into()));
            match &r {
                Ok(msg) => me.log(format!("Done: {msg}")),
                Err(e) => me.log(format!("FAILED: {e}")),
            }
            me.clear_progress();
            *me.0.result.lock().unwrap() = Some(r);
            me.0.running.store(false, Ordering::SeqCst);
            me.0.finished.store(true, Ordering::Relaxed);
            let _ = ticker.join();
            repaint.request_repaint();
        });
        true
    }

    /// Run an external program, streaming its output into the log. Fails on a
    /// non-zero exit; kills the program if the job is cancelled.
    pub fn run(&self, cmd: &mut Command) -> Result<(), String> {
        self.check()?;
        let shown = format!(
            "> {} {}",
            Path::new(cmd.get_program())
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
            cmd.get_args()
                .map(|a| a.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ")
        );
        self.log(shown);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        no_window(cmd);
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "couldn't start {}: {e}",
                cmd.get_program().to_string_lossy()
            )
        })?;
        let pipes: Vec<Box<dyn Read + Send>> = vec![
            Box::new(child.stdout.take().unwrap()),
            Box::new(child.stderr.take().unwrap()),
        ];
        // When the program last printed something, and what.
        let last = Arc::new(Mutex::new((Instant::now(), String::new())));
        // Lines worth quoting if it fails (errors and panics first).
        let tail: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let readers: Vec<_> = pipes
            .into_iter()
            .map(|p| {
                let me = self.clone();
                let last = last.clone();
                let tail = tail.clone();
                std::thread::spawn(move || {
                    for line in BufReader::new(p).split(b'\n').map_while(Result::ok) {
                        let s = String::from_utf8_lossy(&line);
                        let s = s.trim_end_matches('\r');
                        // Progress lines that redraw themselves (\r) keep only the last.
                        let s = s.rsplit('\r').next().unwrap_or(s);
                        if !s.trim().is_empty() {
                            let mut t = tail.lock().unwrap();
                            t.push(strip_ansi(s.trim()));
                            if t.len() > 40 {
                                t.remove(0);
                            }
                            drop(t);
                            *last.lock().unwrap() = (Instant::now(), s.trim().to_string());
                            me.log(s.to_string());
                        }
                    }
                })
            })
            .collect();
        // A long silent step (rustc on a big generated crate takes 15-40 minutes
        // without printing) must not look like a hang: keep the status line
        // moving and say so in the log every couple of minutes.
        let started = Instant::now();
        let label = self.get_progress().map(|p| p.1).unwrap_or_else(|| self.title());
        let mut said = 0u64;
        let status = loop {
            if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
                break st;
            }
            let (at, what) = last.lock().unwrap().clone();
            let quiet = at.elapsed().as_secs();
            if quiet >= 20 {
                let mins = started.elapsed().as_secs() / 60;
                let secs = started.elapsed().as_secs() % 60;
                self.progress(0.0, format!("{label} - still working, {mins}:{secs:02} so far (no output for {quiet} s)"));
                if quiet / 120 > said {
                    said = quiet / 120;
                    self.log(format!(
                        "  ... still working ({mins} min so far; last: {}). Big games take 15-40 minutes here; \
                         this is normal, not a hang. Cancel keeps what is done.",
                        if what.is_empty() { "-" } else { &what }
                    ));
                }
            } else {
                said = 0;
            }
            if self.cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                for r in readers {
                    let _ = r.join();
                }
                return Err("Cancelled".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        for r in readers {
            let _ = r.join();
        }
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "{} failed ({status}){}",
                Path::new(cmd.get_program())
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy(),
                failure_reason(&tail.lock().unwrap())
            ))
        }
    }
}

/// The lines that say why a program failed: its error/panic lines, or else
/// its last line.
fn failure_reason(lines: &[String]) -> String {
    let key = |l: &String| {
        let x = l.to_lowercase();
        x.contains("error") || x.contains("panicked") || x.contains("fatal") || x.contains("failed") || x.contains("exceeds")
    };
    // decomp-toolkit (anyhow) puts the reason on the line after "Caused by:".
    let caused: Vec<&String> = lines
        .iter()
        .enumerate()
        .filter(|(i, _)| *i > 0 && lines[i - 1].trim_end().ends_with("Caused by:"))
        .map(|(_, l)| l)
        .collect();
    let mut pick: Vec<&String> = lines.iter().filter(|l| key(l)).collect();
    // A panic's message is on the line after "panicked at".
    if let Some(i) = lines.iter().position(|l| l.contains("panicked at")) {
        if let Some(n) = lines.get(i + 1) {
            if !pick.contains(&n) {
                pick.push(n);
            }
        }
    }
    for c in caused {
        if !pick.contains(&c) {
            pick.push(c);
        }
    }
    if pick.is_empty() {
        pick.extend(lines.last());
    }
    let n = pick.len();
    let s: Vec<&str> = pick.into_iter().skip(n.saturating_sub(3)).map(|l| l.as_str()).collect();
    if s.is_empty() { String::new() } else { format!(": {}", s.join(" | ")) }
}


/// Don't flash a console window for child processes.
pub fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Remove terminal colour codes (dtk, cargo).
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_reason_quotes_the_panic() {
        let lines: Vec<String> = [
            "\u{1b}[32m INFO\u{1b}[0m Rebuilding relocations and splitting",
            "thread '<unnamed>' (27952) panicked at C:\\x\\fixedbitset-0.5.7\\src\\lib.rs:426:9:",
            "insert at index 2416 exceeds fixedbitset size 2416",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
        ]
        .iter()
        .map(|l| strip_ansi(l))
        .collect();
        assert_eq!(lines[0], " INFO Rebuilding relocations and splitting");
        let r = failure_reason(&lines);
        assert!(r.contains("panicked at") && r.contains("exceeds fixedbitset size 2416"), "{r}");
        assert_eq!(failure_reason(&["done".into()]), ": done");
    }

    #[test]
    fn strips_colours() {
        assert_eq!(
            super::strip_ansi("\x1b[32m INFO\x1b[0m Loading"),
            " INFO Loading"
        );
    }
}
