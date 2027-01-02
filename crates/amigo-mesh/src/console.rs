//! The text console on USB.
//!
//! [`Console`] owns the port. It gives each line that is typed to the [`ConsolePort`] of the node,
//! and prints the replies and the [`Log`]. It works in every mode of the node. It belongs on the
//! executor with the lowest priority: nothing else waits for it, and a host that stops reading
//! costs the node nothing.
//!
//! What goes to the host looks like the console of MeshCore's repeater
//! (`examples/simple_repeater/main.cpp:125-166`), with these additions: backspace works, LF alone
//! also ends a line, and a line that is too long is refused.

mod editor;
mod log;

use core::future::{Future, pending};

use amigo_core::ReplyText;
use amigo_radio::{Duration, Instant};
use embassy_futures::select::{Either, Either4, select, select4};
use heapless::{String, Vec};

pub use editor::{BadLine, Editor, FRAME, Step};
pub use log::{LOG_SIZE, Log, MAX_LOG_LINE, StatusLine};

use crate::radio_task::Time;
use crate::start::{ConsolePort, ConsoleReply, LineTooLong};

/// How long the host may take for each piece. After that, it counts as stalled.
pub const WRITE_LIMIT: Duration = Duration::from_millis(250);
/// The silence that ends a control frame.
pub const FRAME_SILENCE: Duration = Duration::from_millis(100);
/// Programs take what comes without `  -> ` until the port has been silent for 400 ms.
pub const LOG_PAUSE: Duration = Duration::from_millis(500);
/// For somebody who has left a line unfinished.
pub const TYPING_PAUSE: Duration = Duration::from_secs(10);
/// How long the next line waits for the reply to the one before. Many commands have none.
const REPLY_PAUSE: Duration = Duration::from_millis(100);
/// For the next part of a long reply.
const PART_LIMIT: Duration = Duration::from_secs(5);

const ARROW: &str = "  -> ";
const END: &str = "\r\n";
/// What the driver of the chip reads and writes at once.
const PACKET: usize = 64;
/// Lines of the log, before replies get a turn.
const LOG_BURST: usize = 16;

/// From the host.
#[allow(
    async_fn_in_trait,
    reason = "used with a known type, so callers can see whether its futures are Send"
)]
pub trait Input {
    /// Waits for at least one byte. If it is dropped before it ends, nothing is lost.
    async fn read(&mut self, buffer: &mut [u8]) -> usize;
}

/// To the host. Both functions wait for as long as the host takes nothing, and may be dropped at
/// any time.
#[allow(
    async_fn_in_trait,
    reason = "used with a known type, so callers can see whether its futures are Send"
)]
pub trait Output {
    /// Writes at least one byte of `bytes`, and returns how many. If it is dropped before it
    /// ends, it has written nothing.
    async fn write(&mut self, bytes: &[u8]) -> usize;

    /// Waits until the host has taken everything.
    async fn flush(&mut self);
}

#[cfg(feature = "esp32s3")]
mod chip {
    use core::future::pending;

    use esp_hal::Async;
    use esp_hal::usb::usb_serial_jtag::{UsbSerialJtagRx, UsbSerialJtagTx};

    impl super::Input for UsbSerialJtagRx<'_, Async> {
        async fn read(&mut self, buffer: &mut [u8]) -> usize {
            match self.read_async(buffer).await {
                Ok(count) => count,
                // The driver has no errors here.
                Err(_) => pending().await,
            }
        }
    }

    impl super::Output for UsbSerialJtagTx<'_, Async> {
        async fn write(&mut self, bytes: &[u8]) -> usize {
            match self.write_async(bytes).await {
                Ok(count) => count,
                Err(_) => pending().await,
            }
        }

        async fn flush(&mut self) {
            if self.flush_async().await.is_err() {
                pending().await
            }
        }
    }
}

/// A reply of which not everything has come.
struct Parts {
    until: Instant,
}

/// Runs the console. See the [module](self).
pub struct Console<'a, I, O, T> {
    port: ConsolePort<'a>,
    input: I,
    screen: Screen<O, T>,
    log: &'a Log,
    editor: Editor,
    /// What was read and not yet looked at.
    unread: Vec<u8, PACKET>,
    last_input: Instant,
    /// The line before may still be answered.
    answer_until: Option<Instant>,
    parts: Option<Parts>,
    /// No log before this.
    log_from: Instant,
    /// A line of the log that the host has not taken whole.
    held: Option<log::Text>,
}

impl<'a, I: Input, O: Output, T: Time> Console<'a, I, O, T> {
    /// `input` and `output` are the two halves of the port. Nothing else may use it, but for the
    /// message of a panic.
    pub fn new(port: ConsolePort<'a>, input: I, output: O, time: T, log: &'a Log) -> Self {
        let now = time.now();
        Self {
            port,
            input,
            screen: Screen {
                output,
                time,
                stalled: false,
            },
            log,
            editor: Editor::new(),
            unread: Vec::new(),
            last_input: now,
            answer_until: None,
            parts: None,
            log_from: now,
            held: None,
        }
    }

    pub async fn run(mut self) -> ! {
        loop {
            let now = self.screen.time.now();
            if self.answer_until.is_some_and(|until| until <= now) {
                self.answer_until = None;
            }
            if self.parts.as_ref().is_some_and(|parts| parts.until <= now) {
                self.end_reply().await;
            }
            // Like MeshCore, one line after the other, so that replies stay with their commands.
            let may_read = self.answer_until.is_none() && self.parts.is_none();
            if may_read && !self.unread.is_empty() {
                self.look_at_input().await;
            } else {
                self.wait(now, may_read).await;
            }
        }
    }

    /// Waits for the next thing, and does it.
    async fn wait(&mut self, now: Instant, may_read: bool) {
        let log_at = self.log_at();
        let may_log = self.parts.is_none() && log_at <= now;
        let in_frame = self.editor.is_in_frame();
        let wakes = [
            self.answer_until,
            self.parts.as_ref().map(|parts| parts.until),
            (in_frame && may_read).then(|| self.last_input + FRAME_SILENCE),
            (log_at > now).then_some(log_at),
        ];
        let wake = wakes.into_iter().flatten().min();

        let Self {
            port,
            input,
            screen:
                Screen {
                    output,
                    time,
                    stalled,
                },
            log,
            held,
            ..
        } = self;
        let mut buffer = [0; PACKET];
        let read = when(may_read, input.read(&mut buffer));
        let host = async {
            if *stalled {
                output.flush().await;
                None
            } else if !may_log {
                pending().await
            } else if let Some(line) = held.take() {
                Some(line)
            } else {
                Some(log.next().await)
            }
        };
        let timer = async {
            match wake {
                Some(at) => time.wait_until(at).await,
                None => pending().await,
            }
        };
        // The order matters: bytes that are there come before the end of a silence.
        match select4(port.next_reply(), read, host, timer).await {
            Either4::First(reply) => self.print_reply(&reply).await,
            Either4::Second(count) => {
                if let Some(bytes) = buffer.get(..count) {
                    // Cannot fail: it was empty, and has the same size.
                    let _ = self.unread.extend_from_slice(bytes);
                }
            }
            Either4::Third(Some(line)) => self.print_log(line).await,
            Either4::Third(None) => {
                self.screen.stalled = false;
                // The last thing may have been cut off.
                self.screen.put(END).await;
                self.show_line_again().await;
            }
            Either4::Fourth(()) => {
                let silence_ends = self.last_input + FRAME_SILENCE;
                if in_frame && may_read && self.screen.time.now() >= silence_ends {
                    self.editor.silence();
                }
            }
        }
    }

    /// When the log may go on: not while somebody is typing, nor right after a command or reply.
    fn log_at(&self) -> Instant {
        if self.editor.is_empty() {
            self.log_from
        } else {
            self.log_from.max(self.last_input + TYPING_PAUSE)
        }
    }

    // ---- Input ----

    /// Goes through what was read, up to the end of a line.
    async fn look_at_input(&mut self) {
        // What had to wait here counts as new, because the rest of a frame may still be on its way.
        self.last_input = self.screen.time.now();
        // Erasing takes three bytes.
        let mut echo = Vec::<u8, { 3 * PACKET + 2 }>::new();
        let mut used = 0;
        let mut has_ended = false;
        for byte in &self.unread {
            used += 1;
            let had_text = !self.editor.is_empty();
            // Cannot fail: there is room for the longest echo.
            let _ = match self.editor.feed(*byte) {
                Step::Nothing => Ok(()),
                Step::Echo(byte) => echo.push(byte).map_err(|_| ()),
                Step::Erase => echo.extend_from_slice(b"\x08 \x08").map_err(|_| ()),
                Step::Frame if !had_text => Ok(()),
                Step::Frame => echo.extend_from_slice(END.as_bytes()).map_err(|_| ()),
                Step::End => {
                    has_ended = true;
                    echo.extend_from_slice(END.as_bytes()).map_err(|_| ())
                }
            };
            if has_ended {
                break;
            }
        }
        self.unread.drain(..used);
        self.screen.write(&echo).await;
        if has_ended {
            self.take_line().await;
        }
    }

    async fn take_line(&mut self) {
        let result = match self.editor.line() {
            Ok(line) => {
                let taken = self.port.command(line).await;
                taken.map_err(|LineTooLong| BadLine::TooLong)
            }
            Err(error) => Err(error),
        };
        self.editor.clear();
        let now = self.screen.time.now();
        self.log_from = now + LOG_PAUSE;
        match result {
            Ok(()) => self.answer_until = Some(now + REPLY_PAUSE),
            Err(error) => {
                let mut text = String::<64>::new();
                // Cannot fail: the texts are short.
                let _ = core::fmt::write(&mut text, format_args!("{ARROW}{error}{END}"));
                self.screen.put(&text).await;
            }
        }
    }

    // ---- Output ----

    async fn print_reply(&mut self, reply: &ConsoleReply) {
        const SIZE: usize = END.len() + ARROW.len() + ReplyText::MAX;

        let mut text = String::<SIZE>::new();
        if self.parts.is_none() {
            if !self.editor.is_empty() {
                let _ = text.push_str(END);
            }
            if reply.is_framed() {
                let _ = text.push_str(ARROW);
            }
        }
        // A host looks for the first CR LF, so there is none inside.
        let clean = |c| if c == '\n' { c } else { editor::printable(c) };
        for c in reply.text().chars().map(clean) {
            let _ = text.push(c);
        }
        self.screen.put(&text).await;

        self.answer_until = None;
        let now = self.screen.time.now();
        if reply.has_more() {
            self.parts = Some(Parts {
                until: now + PART_LIMIT,
            });
        } else {
            self.end_reply().await;
        }
    }

    async fn end_reply(&mut self) {
        self.parts = None;
        self.screen.put(END).await;
        self.show_line_again().await;
        self.log_from = self.screen.time.now() + LOG_PAUSE;
    }

    async fn print_log(&mut self, first: log::Text) {
        if !self.editor.is_empty() {
            self.screen.put(END).await;
        }
        let mut next = Some(first);
        for _ in 0..LOG_BURST {
            let Some(line) = next.take() else {
                break;
            };
            self.screen.put(&line).await;
            self.screen.put(END).await;
            if self.screen.stalled {
                // It is printed once more, whole, when the host reads again.
                self.held = Some(line);
                return;
            }
            next = self.log.try_next();
        }
        self.held = next;
        self.show_line_again().await;
    }

    /// Shows the unfinished line after something else was printed. See [`Editor::again`].
    async fn show_line_again(&mut self) {
        let mut piece = String::<PACKET>::new();
        for c in self.editor.again() {
            if piece.push(c).is_err() {
                self.screen.put(&piece).await;
                piece.clear();
                let _ = piece.push(c);
            }
        }
        self.screen.put(&piece).await;
    }
}

/// The host's side.
struct Screen<O, T> {
    output: O,
    time: T,
    /// The host takes nothing. Until it does, everything but the log is thrown away.
    stalled: bool,
}

impl<O: Output, T: Time> Screen<O, T> {
    async fn put(&mut self, text: &str) {
        self.write(text.as_bytes()).await;
    }

    async fn write(&mut self, mut bytes: &[u8]) {
        if self.stalled || bytes.is_empty() {
            return;
        }
        while !bytes.is_empty() {
            let Some(count) = in_time(&self.time, self.output.write(bytes)).await else {
                self.stalled = true;
                return;
            };
            bytes = bytes.get(count..).unwrap_or_default();
        }
        self.stalled = in_time(&self.time, self.output.flush()).await.is_none();
    }
}

/// `None` if it takes longer than [`WRITE_LIMIT`].
async fn in_time<R>(time: &impl Time, work: impl Future<Output = R>) -> Option<R> {
    match select(work, time.wait_until(time.now() + WRITE_LIMIT)).await {
        Either::First(result) => Some(result),
        Either::Second(()) => None,
    }
}

/// Never ends if it is not wanted.
async fn when<R>(is_wanted: bool, work: impl Future<Output = R>) -> R {
    if is_wanted {
        work.await
    } else {
        pending().await
    }
}

#[cfg(test)]
mod tests;
