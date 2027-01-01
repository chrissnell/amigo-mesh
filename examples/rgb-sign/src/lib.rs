//! A sign of coloured lights that shows the texts of one channel.
//!
//! Anyone in the channel can write to it. Its colour, brightness and movement can be changed only
//! with a signed command, and are kept over a restart.

#![no_std]

use core::convert::Infallible;

use amigo_mesh::handle::{
    Channel, Either3, Filter, Kv, Mesh, Message, Port, SubscribeError, select3,
};
use embedded_hal_async::delay::DelayNs;

/// The channel whose texts are shown.
pub const CHANNEL: &str = "sign";

/// For commands. Other applications must not use this port, see `docs/ports.md`.
pub const PORT: Port = Port(16);

/// Time between two steps of a moving text.
const STEP_MS: u32 = 150;

/// Key of the style in the key-value store.
const STYLE: &str = "style";

/// The lights. The board implements it.
pub trait Panel {
    /// Shows the start of `text`, as much as fits. An empty text turns the lights off.
    fn show(&mut self, text: &str, style: Style) -> impl Future<Output = ()>;
}

/// How the text looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    /// Red, green and blue.
    pub colour: [u8; 3],
    pub brightness: u8,
    /// The text moves, so that a long one can be read.
    pub moving: bool,
}

/// What the sign answers to a command: one byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Done = 0,
    /// The command is for another version of this application, or wrong.
    NotUnderstood = 1,
    /// The new style is in use, but will be lost at the next restart.
    NotSaved = 2,
}

impl Style {
    const DEFAULT: Self = Self {
        colour: [255, 160, 0],
        brightness: 64,
        moving: true,
    };

    /// Of this format. It comes first, so that later versions can tell.
    const VERSION: u8 = 0;

    /// The contents of a command, and of what is saved.
    pub const fn to_bytes(self) -> [u8; 6] {
        let [red, green, blue] = self.colour;
        let moving = self.moving as u8;
        [Self::VERSION, red, green, blue, self.brightness, moving]
    }

    pub const fn from_bytes(bytes: &[u8]) -> Option<Self> {
        match *bytes {
            [Self::VERSION, red, green, blue, brightness, moving @ 0..=1] => Some(Self {
                colour: [red, green, blue],
                brightness,
                moving: moving == 1,
            }),
            _ => None,
        }
    }
}

/// Runs the sign. It returns only if the node has no room for it.
pub async fn run<P: Panel, D: DelayNs>(
    mesh: Mesh,
    kv: Kv,
    mut panel: P,
    mut delay: D,
) -> Result<Infallible, SubscribeError> {
    let mut style = load(kv).await;
    panel.show("", style).await;

    let channel = find_channel(mesh).await?;
    let mut texts = mesh.subscribe(Filter::text().channel(channel.id))?;
    let mut commands = mesh.subscribe(Filter::port(PORT).from_admin())?;

    let mut shown: Option<Message> = None;
    let mut start = 0;
    loop {
        let text = shown.as_ref().map_or("", Message::text);
        panel.show(text.get(start..).unwrap_or(""), style).await;

        let step = async {
            if style.moving && !text.is_empty() {
                delay.delay_ms(STEP_MS).await;
            } else {
                core::future::pending().await
            }
        };
        match select3(texts.next(), commands.next(), step).await {
            Either3::First(message) => {
                shown = Some(message);
                start = 0;
            }
            Either3::Second(command) => {
                let answer = match Style::from_bytes(command.bytes()) {
                    Some(new) => {
                        style = new;
                        start = 0;
                        match kv.set(STYLE, &new.to_bytes()).await {
                            Ok(()) => Answer::Done,
                            Err(_) => Answer::NotSaved,
                        }
                    }
                    None => Answer::NotUnderstood,
                };
                // Not everyone wants to know. Then there is nobody to tell.
                let _ = command.reply(&[answer as u8]).await;
            }
            Either3::Third(()) => start = next_start(text, start),
        }
    }
}

async fn load(kv: Kv) -> Style {
    let mut buffer = [0; 16];
    match kv.get(STYLE, &mut buffer).await {
        Ok(Some(bytes)) => Style::from_bytes(bytes).unwrap_or(Style::DEFAULT),
        _ => Style::DEFAULT,
    }
}

/// The operator may add the channel later, so this waits for it.
async fn find_channel(mesh: Mesh) -> Result<Channel, SubscribeError> {
    let mut changes = mesh.changes()?;
    loop {
        if changes.next().await.channels
            && let Some(channel) = mesh.channel_named(CHANNEL).await
        {
            return Ok(channel);
        }
    }
}

/// One character further, and back to the start after the last.
fn next_start(text: &str, start: usize) -> usize {
    let mut rest = text.get(start..).unwrap_or("").chars();
    match rest.next() {
        Some(first) if rest.next().is_some() => start + first.len_utf8(),
        _ => 0,
    }
}
