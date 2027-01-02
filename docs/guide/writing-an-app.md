# Writing an application

An application is a library with one `async` function. `main` gives it a `Mesh` and what it needs of
the hardware. It does not know the board, so it also runs on a computer, in tests.

- [Start a new application](#how-do-i-start-a-new-application)
- [Receive messages](#how-do-i-receive-messages)
- [Send messages](#how-do-i-send-messages)
- [Let the node sleep](#how-do-i-let-the-node-sleep)
- [Save values](#how-do-i-save-values)
- [Report from a battery](#how-do-i-report-from-a-battery)
- [Publish readings and settings](#how-do-i-publish-readings-and-settings)
- [Do several things at once](#how-do-i-do-several-things-at-once)
- [Test without a radio](#how-do-i-test-without-a-radio)
- [Start applications in `main`](#how-do-i-start-applications-in-main)

Every example here is complete, and is compiled with the tests of this library. The names are all
in `amigo_mesh::handle`, and their documentation has the details. Larger examples:

| Application | Shows |
|---|---|
| [`rgb-sign`](../../examples/rgb-sign/src/lib.rs) | Texts of one channel, signed commands, saved values |
| [`messenger`](../../examples/messenger/src/lib.rs) | Contacts and channels on a screen, and what became of each message |
| [`sensor`](../../examples/sensor/src/lib.rs) | Reports that are kept until they have arrived, a setting, sleep |

## How do I start a new application?

```toml
[dependencies]
amigo-mesh = "0.1"
embedded-hal-async = "1.0"

[dev-dependencies]
amigo-mesh = { version = "0.1", features = ["fake"] }
critical-section = { version = "1.2", features = ["std"] }
```

Use edition 2024, and Rust 1.100 or later. `src/lib.rs`, with `#![no_std]` as its first line:

```rust
use amigo_mesh::handle::{Filter, Mesh, Outgoing, Sender, SubscribeError};

/// Answers every text that is sent to this node.
pub async fn run(mesh: Mesh) -> Result<(), SubscribeError> {
    let mut texts = mesh.subscribe(Filter::text().direct())?;
    loop {
        let message = texts.next().await;
        if let Sender::Node(key) = message.sender() {
            let _outcome = mesh.send_and_wait(Outgoing::text(key, "got it")).await;
        }
    }
}
```

- For hardware, use the traits of `embedded-hal-async`, or write one of your own, like `Panel` in
  `rgb-sign`. The board implements it.
- Data and commands need a port. Take one from `0xC000` for a start, and see
  [the list of ports](../ports.md) before you publish.
- All applications on a device share the places for subscriptions and sends, which `main` chooses.
  They also share 4 places for `mesh.changes()`, 16 readings and 8 settings. Say in your
  documentation how many you need at most.

## How do I receive messages?

Subscribe once, before the loop. Messages that come before that are not for you.

**Texts to this node:**

```rust
use amigo_mesh::handle::{Filter, Mesh, SubscribeError};

async fn run(mesh: Mesh) -> Result<(), SubscribeError> {
    let mut texts = mesh.subscribe(Filter::text().direct())?;
    loop {
        let message = texts.next().await;
        show(message.text());
    }
}

fn show(_text: &str) {}
```

**One channel.** An operator can add it later, so look again when the channels change:

```rust
use amigo_mesh::handle::{Filter, Mesh, Sender, SubscribeError};

async fn run(mesh: Mesh) -> Result<(), SubscribeError> {
    let mut changes = mesh.changes()?;
    let channel = loop {
        // The first time, this returns at once.
        changes.next().await;
        if let Some(channel) = mesh.channel_named("weather").await {
            break channel;
        }
    };
    let mut texts = mesh.subscribe(Filter::text().channel(channel.id))?;
    loop {
        let message = texts.next().await;
        // Anyone in the channel can use any name.
        if let Sender::Claimed(name) = message.sender() {
            show(name, message.text());
        }
    }
}

fn show(_name: &str, _text: &str) {}
```

**Data on a port, with an answer:**

```rust
use amigo_mesh::handle::{Filter, Mesh, Port, SubscribeError};

const PORT: Port = Port(0xC000);

async fn run(mesh: Mesh) -> Result<(), SubscribeError> {
    let mut questions = mesh.subscribe(Filter::port(PORT).direct())?;
    loop {
        let question = questions.next().await;
        let answer: &[u8] = match question.bytes() {
            [0] => b"21.5",
            _ => b"?",
        };
        // An error if the sender did not ask for an answer. Then there is nobody to tell.
        let _ = question.reply(answer).await;
    }
}
```

**Signed commands.** For everything that a stranger must not do. Only people on the node's list of
signers can send them, and each arrives once:

```rust
use amigo_mesh::handle::{Filter, Mesh, Port, SubscribeError};

const PORT: Port = Port(0xC000);

async fn run(mesh: Mesh) -> Result<(), SubscribeError> {
    let mut commands = mesh.subscribe(Filter::port(PORT).from_admin())?;
    loop {
        let command = commands.next().await;
        let done = match command.bytes() {
            [on @ 0..=1] => {
                switch(*on == 1);
                true
            }
            _ => false,
        };
        // Answer also what you refuse. Otherwise the sender only knows that the command has arrived.
        let _ = command.reply(&[u8::from(done)]).await;
    }
}

fn switch(_on: bool) {}
```

Rules:

- **Other messages than signed commands can come twice.** Put a number into what must be counted
  once.
- **Read your queue.** When it is full, the oldest messages are dropped, and `missed` counts them.
  Signed commands are not dropped. When there is no room for another, its sender is told so.
- **The sender gets a confirmation as soon as an application receives texts, or data on this port.**
  That your filter leaves the message out changes nothing. One exception: if everybody on this port
  has `from_admin`, the node refuses data without a signature by itself.
- **A signed command comes only to `from_admin`.** To take data on the same port too, subscribe twice.
- **`reply` needs a sender that waits.** If it did not use `want_reply`, you get an error, also for a
  command. There are 8 seconds for an answer.
- A text from a room can be from any of its members. `direct()` leaves rooms out.
- Bytes come from the radio. Check them with `match` or `get`, and never with `[i]`.

## How do I send messages?

**To a contact:**

```rust
use amigo_mesh::handle::{Mesh, Outcome, Outgoing, PublicKey};

async fn alarm(mesh: Mesh, friend: PublicKey) -> bool {
    match mesh.send_and_wait(Outgoing::text(friend, "water!")).await {
        Outcome::Delivered => true,
        // `outcome` says why in a few words, for a screen or a log.
        outcome => {
            log(outcome);
            false
        }
    }
}

fn log(_what: impl core::fmt::Display) {}
```

**To a channel.** Nobody confirms it, and every relay in reach repeats it. So send reports to a
contact instead:

```rust
use amigo_mesh::handle::{Mesh, Outcome, Outgoing};

async fn announce(mesh: Mesh) -> Option<Outcome> {
    let channel = mesh.channel_named("weather").await?;
    let message = Outgoing::channel_text(channel.id, "storm is coming");
    Some(mesh.send_and_wait(message).await)
}
```

**Data that the other application must have stored.** `Delivered` only means that the other node has
it. So ask for an answer:

```rust
use amigo_mesh::handle::{Mesh, Outcome, Outgoing, Port, PublicKey};

const PORT: Port = Port(0xC000);

async fn report(mesh: Mesh, base: PublicKey, reading: &[u8]) -> bool {
    let message = Outgoing::data(base, PORT, reading).want_reply();
    match mesh.send_and_wait(message).await {
        Outcome::Replied(answer) => answer.bytes() == b"ok",
        _ => false,
    }
}
```

`Outgoing::command` is the same with a signature, for a node that has this one on its list. To reach
a contact that sleeps, add `hold_until_heard(limit)`. **If you need every item, do not mix messages with
and without it to one contact.** A newer one can overtake one that waits, and the contact then no longer
takes the older one.

**To several contacts, one after the other.** Wait for the outcome of one message before you write to
the next contact. Nodes confirm after a fixed short time. If two get a message at the same moment and
do not hear each other, both confirm at once, and you may hear neither, at every attempt.

| Message | Most bytes |
|---|---|
| `text` | 160 |
| `channel_text` | `mesh.status().channel_text_limit()`, because the name of the node is in front |
| `data` | 158, or 157 with `hold_until_heard` |
| `command` | 90 |
| `channel_data` | 158 |
| `plain_channel_data` | 165 |
| An answer | `message.reply_limit()` |

| Outcome | Means |
|---|---|
| `Delivered` | The other node has it. Only for contacts. |
| `Replied(answer)` | The other application has answered. Only with `want_reply`. |
| `Relayed` | Another node has passed it on. The most that is known for a channel. |
| `Sent` | It was sent, and nobody was heard passing it on |
| `Failed(NoAck)`, `Failed(NoReply)` | Nobody confirmed or answered. **It can have arrived all the same.** |
| `Failed(Expired)` | The time of `hold_until_heard` is over. The contact was never heard, or did not answer. **It can have arrived all the same, and a command can have been carried out.** |
| `Failed(Stale)` | The contact has had a newer command and refuses this one. **If it was held, it can have been carried out before.** |
| `Failed(NoListener)`, `Failed(Refused)` | No application there takes it. Sending it again does not help until somebody changes that node. |
| `Failed(TooLarge)`, `Failed(NotAllowed)` | A mistake in your application |
| `Failed(..)` with another reason | It did not work this time. Try again later, and not at once. Begin with a minute or two, and double it up to an hour. |

**`QueueFull` is no exception**, whether it comes from `send` or as an outcome. Do not wait for
`mesh.changes()` instead. That tells you also that your own message has failed, and you would try
again without a pause.

## How do I let the node sleep?

On a battery, say when the node can sleep. **Until you say so, you keep it awake.** It sleeps when all
applications agree, until the first of them wants to be awake again.

```rust
use core::pin::pin;
use core::time::Duration;

use amigo_mesh::handle::{Either, Filter, Kv, Mesh, Message, Port, SubscribeError, select};
use embedded_hal_async::delay::DelayNs;

const PORT: Port = Port(0xC000);
const SECONDS: u32 = 900;

async fn run(mesh: Mesh, kv: Kv, mut delay: impl DelayNs) -> Result<(), SubscribeError> {
    let mut commands = mesh.subscribe(Filter::port(PORT).from_admin())?;
    loop {
        let count = measure().await;
        // First save, because sleep is a restart.
        let _ = kv.set("count", &count.to_le_bytes()).await;
        // Before the loop, or each command would start it anew.
        let mut pause = pin!(delay.delay_ms(SECONDS * 1000));
        loop {
            mesh.can_sleep(Some(Duration::from_secs(SECONDS.into())));
            // If the node stays awake, this goes on as usual.
            match select(commands.next(), pause.as_mut()).await {
                Either::First(command) => carry_out(command).await,
                Either::Second(()) => break,
            }
        }
        mesh.busy();
    }
}

async fn measure() -> u32 {
    7
}

async fn carry_out(command: Message) {
    let _ = command.reply(b"ok").await;
}
```

- **Everything that is not saved is gone after sleep**: variables, queues, messages on their way,
  telemetry. `run` starts from its beginning. Wait for the outcome of what you send before you call
  `can_sleep`.
- `can_sleep(None)` means that you do not need to be woken.
- `busy` takes the report back. Taking a message or a request for a setting does it too, so **report
  again when you have finished with it**.
- A message that waits in your queue also keeps the node awake.
- Call `can_sleep` also before `run` returns. The last report stays.
- **While the node sleeps, it receives nothing.** Before that it listens for a while, and nodes that
  used `hold_until_heard` send then. You need not wait for it.
- **You cannot ask to be woken by a pin**, such as a button or a door contact. The board must set that
  up, so say it in the documentation of your hardware trait. `run` is not told why the node woke up:
  compare the hardware with what you have saved.

The node can wake up earlier than you asked, for another application, or later, because `can_sleep`
counts anew from each call. If that matters, save when your turn is:

```rust
use amigo_mesh::handle::Mesh;

const SECONDS: u32 = 900;

/// How long it is until `turn`, in seconds since 1970.
fn seconds_left(mesh: Mesh, turn: u32) -> u32 {
    match mesh.time() {
        // Somebody can set the clock, so never wait longer than usual.
        Some(now) => turn.saturating_sub(now.0).min(SECONDS),
        // The node has not learned the time yet. Waiting could go on for ever.
        None => 0,
    }
}
```

Only `main` can put the node to sleep. An application that never reports and a hanging one are its
business: see `Sleep` in the documentation.

## How do I save values?

`main` gives each application a `Kv` of its own. Keys have up to 16 bytes, and values up to 256. All
applications together can have 128 values.

```rust
use amigo_mesh::handle::{Kv, KvError};

async fn load_level(kv: Kv) -> u8 {
    let mut buffer = [0; 1];
    match kv.get("level", &mut buffer).await {
        Ok(Some([level @ 0..=100])) => *level,
        // Nothing saved, not readable now, or from another version.
        _ => 50,
    }
}

async fn save_level(kv: Kv, level: u8) -> Result<(), KvError> {
    kv.set("level", &[level]).await
}
```

`Ok(None)` means that nothing is saved, and `Err` that it could not be read. For a setting, that is the
same. For a counter it is not: after an `Err`, try again before you save a new value over the old one.

After `Ok` from `set`, the value is in flash. If the power fails before that, the old value or the new one is
there, and never a mixture. The saves of the node go first, so a call can take a while. It can be
dropped at any time.

Flash wears out. Save when something has changed, and not in every loop: on average at most once a
minute, counted over all applications. That is enough for more than 10 years, also with long values.
For records that must not be lost, such as readings, use `amigo-outbox`, as `sensor` does.

## How do I report from a battery?

Save, send, wait for the answer, and sleep. What has not arrived is sent again later, also after sleep
or a restart:

```rust
use core::time::Duration;

use amigo_mesh::handle::{Kv, Mesh, Outcome, Outgoing, Port, PublicKey};
use embedded_hal_async::delay::DelayNs;

const PORT: Port = Port(0xC000);
const INTERVAL: u32 = 900;
const FIRST_RETRY: u32 = 120;

async fn run(mesh: Mesh, kv: Kv, mut delay: impl DelayNs, base: PublicKey) {
    loop {
        // Each round begins with what is saved. So it does not matter if the node has slept.
        let mut saved = [0; 5];
        let (tries, reading) = match kv.get("report", &mut saved).await {
            Ok(Some(&[tries, a, b, c, d])) if tries > 0 => (tries, [a, b, c, d]),
            // The last one has arrived, or cannot be read. A new one is better than none.
            _ => (0, measure().await.to_le_bytes()),
        };
        let tries = tries.saturating_add(1);
        save(kv, tries, reading).await;

        let message = Outgoing::data(base, PORT, &reading).want_reply();
        let seconds = match mesh.send_and_wait(message).await {
            Outcome::Replied(answer) if answer.bytes() == b"ok" => {
                save(kv, 0, reading).await;
                INTERVAL
            }
            // 2 minutes, then 4, and at most 64.
            _ => FIRST_RETRY << (tries.min(6) - 1),
        };

        mesh.can_sleep(Some(Duration::from_secs(seconds.into())));
        delay.delay_ms(seconds * 1000).await;
        mesh.busy();
    }
}

/// `tries` is 0 for a reading that has arrived.
async fn save(kv: Kv, tries: u8, [a, b, c, d]: [u8; 4]) {
    // Without flash, the reading can still arrive, and is only not sent again.
    let _ = kv.set("report", &[tries, a, b, c, d]).await;
}

async fn measure() -> u32 {
    7
}
```

- The base can get the same reading twice, because its answer can be lost.
- This keeps one reading, and takes no new one until it has arrived. To keep many, use `amigo-outbox`.
- If another application wakes the node, this tries earlier. See `seconds_left` above.

## How do I publish readings and settings?

Any MeshCore app can ask for the readings. An admin can change the setting:

```rust
use core::time::Duration;

use amigo_mesh::handle::{Mesh, Reading, SettingError};

async fn run(mesh: Mesh) -> Result<(), SettingError> {
    let mut interval = 60;
    let mut setting = mesh.telemetry().setting("interval", interval)?;
    // Channels from 2. After 5 minutes the value is too old to be shown.
    let temperature = Reading::Temperature(21.5);
    let _ = mesh.telemetry().set(2, temperature, Some(Duration::from_secs(300)));
    loop {
        let request = setting.next().await;
        match request.value().parse() {
            // An error if it took you more than 3 seconds. Then the old value stays.
            Ok(seconds @ 10..=3600) => {
                if request.accept().is_ok() {
                    interval = seconds;
                }
            }
            _ => request.refuse(),
        }
        use_interval(interval);
    }
}

fn use_interval(_seconds: u32) {}
```

If the setting must outlast a restart, save it before you call `accept`. If `accept` then fails, save
the old value again.

For a counter use `Reading::Generic(u32)`, and for a contact `Reading::Presence(bool)`. There are also
`Analog`, `Percentage`, `Humidity`, `Pressure`, `Voltage`, `Current`, `Altitude`, `Distance` and `Gps`. One
channel can have one value of each kind. With `None` in place of the age, the value stays until you
replace it.

## How do I do several things at once?

Wait for all of them in one place, with `select`, `select3` or `select4`, which return an `Either`,
`Either3` or `Either4`. No message is lost when one of the others comes first. But a delay starts anew:
make it before the loop, as in the [example for sleep](#how-do-i-let-the-node-sleep).

`send_and_wait` can take a minute. If commands must not wait for it, keep the ticket instead:

```rust
use core::future::pending;

use amigo_mesh::handle::{
    Either, Filter, Mesh, Outgoing, Port, PublicKey, SubscribeError, Ticket, select,
};

const PORT: Port = Port(0xC000);

async fn run(mesh: Mesh, base: PublicKey) -> Result<(), SubscribeError> {
    let mut commands = mesh.subscribe(Filter::port(PORT).from_admin())?;
    let mut report: Option<Ticket> = None;
    loop {
        let ended = async {
            match &mut report {
                Some(ticket) => ticket.outcome().await,
                None => pending().await,
            }
        };
        match select(commands.next(), ended).await {
            Either::First(command) => {
                let _ = command.reply(b"ok").await;
                // `None` if there is no room. An older report still goes out.
                report = mesh.send(Outgoing::data(base, PORT, b"new state")).ok();
            }
            Either::Second(outcome) => {
                report = None;
                if !outcome.arrived() {
                    // Send it again later, if it must arrive.
                }
            }
        }
    }
}
```

## How do I test without a radio?

`FakeMesh` runs the application, and the test plays the rest of the world. Nothing happens by itself:

```rust
use std::pin::pin;

use amigo_mesh::fake::{FakeMesh, Incoming, SenderSees};
use amigo_mesh::handle::{
    FailReason, Filter, Mesh, NodeType, Outcome, Outgoing, PublicKey, Sender,
};

async fn run(mesh: Mesh) {
    let mut texts = mesh.subscribe(Filter::text().direct()).unwrap();
    loop {
        if let Sender::Node(key) = texts.next().await.sender() {
            let _outcome = mesh.send_and_wait(Outgoing::text(key, "got it")).await;
        }
    }
}

const ANN: PublicKey = PublicKey([7; 32]);

// In `tests/`, this has `#[test]` in front, and there is no `main`.
fn answers_a_text() {
    let mut fake = FakeMesh::new();
    fake.add_contact(ANN, "Ann", NodeType::CHAT);
    let mut app = pin!(run(fake.mesh()));
    assert!(fake.run(app.as_mut()).is_pending()); // It waits for a text.

    let text = Incoming::text(ANN, "hello");
    assert_eq!(fake.receive(text), SenderSees::Delivered);
    assert!(fake.run(app.as_mut()).is_pending()); // It waits for the outcome.

    let sent = fake.take_sent();
    assert_eq!(sent[0].text(), "got it");
    fake.end(sent[0].id, Outcome::Failed(FailReason::NoAck));
    assert!(fake.run(app.as_mut()).is_pending()); // It waits for the next text.
}

fn main() {
    answers_a_text();
}
```

If `receive` returns `NoListener`, your filter does not fit. The fake panics if a test does what a real
mesh cannot, such as a text from somebody who is no contact.

**An answer, a restart and sleep:**

```rust
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use amigo_mesh::fake::{FakeDelay, FakeKv, FakeMesh, reply};
use amigo_mesh::handle::{
    FailReason, Kv, Mesh, NodeType, Outcome, Outgoing, Port, PublicKey,
};
use embedded_hal_async::delay::DelayNs;

const PORT: Port = Port(0xC000);
const BASE: PublicKey = PublicKey([7; 32]);
const MINUTE: Duration = Duration::from_secs(60);

/// Tells the base once that this device is new.
async fn run(mesh: Mesh, kv: Kv, mut delay: impl DelayNs) {
    while !matches!(kv.get("told", &mut [0; 1]).await, Ok(Some(_))) {
        let hello = Outgoing::data(BASE, PORT, b"new").want_reply();
        if let Outcome::Replied(_) = mesh.send_and_wait(hello).await {
            let _ = kv.set("told", &[1]).await;
            break;
        }
        mesh.can_sleep(Some(MINUTE));
        delay.delay_ms(60_000).await;
        mesh.busy();
    }
    mesh.can_sleep(None);
}

// This one is a `#[test]` too.
fn tells_the_base_once() {
    let (flash, delay) = (FakeKv::new(), FakeDelay::new());
    let mut fake = FakeMesh::new();
    fake.add_contact(BASE, "Base", NodeType::SENSOR);
    {
        let mut app = pin!(run(fake.mesh(), flash.handle("hello"), delay.clone()));
        assert!(fake.run(app.as_mut()).is_pending());
        assert_eq!(fake.take_sent().len(), 1);
    } // The application is gone, with its message on the way.

    // Contacts, channels and the time are still there, and so is the flash.
    let mut fake = fake.restart();
    // What `main` has: the right to sleep, and a `Mesh` for each application.
    let (mut sleep, [mesh]) = fake.split();
    let mut app = pin!(run(mesh, flash.handle("hello"), delay.clone()));
    assert!(fake.run(app.as_mut()).is_pending());
    let sent = fake.take_sent();
    {
        // How long the node listens first, and how long applications can keep it awake.
        let mut shutdown = pin!(sleep.shutdown(Duration::ZERO, None));
        assert!(fake.run(shutdown.as_mut()).is_pending()); // The application is busy.
        fake.end(sent[0].id, Outcome::Failed(FailReason::NoAck));
        assert!(fake.run(app.as_mut()).is_pending());
        let Poll::Ready(Ok(permit)) = fake.run(shutdown.as_mut()) else {
            panic!("it does not let the node sleep");
        };
        assert_eq!(permit.wake_after(), Some(MINUTE));
    } // Without the permit, the node stays awake.

    assert_eq!(delay.waiting(), Some(MINUTE));
    delay.elapse();
    assert!(fake.run(app.as_mut()).is_pending());
    let sent = fake.take_sent();
    fake.end(sent[0].id, reply(b"ok"));
    assert!(fake.run(app.as_mut()).is_ready());
}

fn main() {
    tells_the_base_once();
}
```

| To play | Use |
|---|---|
| Data or a command that wants an answer | `Incoming::data(..).wants_reply()`, `Incoming::command(..).wants_reply()`, then `take_replies()` |
| An admin who changes a setting | `request_setting(name, value)`, then `take_setting_answer(name)` |
| Another node that asks for a reading | `reading(channel, kind)` |
| A radio that fails, and works again | `set_radio(Radio::Failed)`, `set_radio(Radio::Ready)` |
| A node with too much to send | `set_queue_full(true)`. The outcome is `Failed(QueueFull)`. |
| No place for a send or a subscription | `FakeMesh::with_resources`, with small numbers |
| Flash that fails | `FakeKv::set_fault(Some(KvError::Flash))` |
| The clock | `set_time(Some(seconds))`. Nothing else moves it. |

- `Incoming::command` is from somebody on the list of signers. Commands from others never reach an
  application.
- To keep the application in a struct, use a `Pin<Box<dyn Future<Output = ()>>>`, and
  `fake.run(Pin::new(&mut app))`.

Test the normal case, a failed radio, a full queue, and a restart while a message is on its way. The
larger examples have all four.

## How do I start applications in `main`?

Put the memory that all applications share in a `static`, start the node with it, and give each
application its own `Mesh`:

```rust
use amigo_mesh::handle::{AppResources, Kv, Mesh};
use amigo_mesh::radio_task::Time;
use amigo_mesh::start::{Boot, ConsolePort, IntoRadio, Platform, Resources, Setup, start};
use amigo_mesh::storage::driver::FlashDriver;
use embassy_futures::join::{join, join3, join4};

/// 6 subscriptions with 4 messages each, and 4 sends. Add up what your applications need.
type Memory = AppResources<6, 4, 4>;
static APPS: Memory = AppResources::new();

/// What belongs to the board. `main` makes it, with `interface: &APPS`.
type Board<R, D, T, P> = Setup<R, D, T, P, &'static Memory>;

async fn run_node<R: IntoRadio, D: FlashDriver, T: Time + Clone, P: Platform>(
    memory: &'static mut Resources<D>,
    board: Board<R, D, T, P>,
) {
    match start(memory, board) {
        Ok(Boot::Normal(node)) => {
            let (applications, console, radio, mesh) = node.split();
            // The name belongs to the saved values. Never change it, or they are not found.
            let saved = applications.kv("display");
            let (_sleep, [answers, display]) = applications.split();
            let applications = join(run_answers(answers), run_display(display, saved));
            join4(radio.run(), mesh.run(), run_console(console), applications).await;
        }
        // The node has crashed several times in a row, or the storage cannot be read. It can still
        // be reached over the mesh and the console, but there is nothing to give to an application.
        Ok(Boot::Safe(node)) => {
            let (console, radio, mesh) = node.split();
            join3(radio.run(), mesh.run(), run_console(console)).await;
        }
        Err(_) => panic!("a store is not inside the flash"),
    }
}

async fn run_answers(mesh: Mesh) {
    mesh.can_sleep(None);
}

async fn run_display(mesh: Mesh, saved: Kv) {
    let mut brightness = [100];
    let _ = saved.get("brightness", &mut brightness).await;
    mesh.can_sleep(None);
}

async fn run_console(mut console: ConsolePort<'static>) {
    loop {
        let reply = console.next_reply().await;
        println!("{}", reply.text());
    }
}
```

- This needs the crate `embassy-futures`.
- **Never give the same `Mesh` to two applications**, or one of them could put the node to sleep while
  the other works. If `main` itself sends or receives, it takes one too.
- If there is not enough memory in `APPS`, `subscribe` and `send` return an error. Nothing else
  happens, so handle it, and show it in a test.
- On the chip, do not run everything in one executor as above. The radio goes on an interrupt
  executor, and the mesh in a thread with a higher priority than the applications. An application
  can then calculate for as long as it likes, and the node goes on.
- A `Mesh` can be used from every priority, and by several tasks at once.
- On the ESP32-S3, call `start::after_panic` in your panic handler. It writes down where the program
  stopped, and an admin can read that over the mesh with `crash`. After three crashes in a row the
  node starts in safe mode, without your application, until somebody types `reboot` or 6 hours have
  passed. Of the message of a panic, only a fixed text is kept: `panic!("no screen")` is, and
  `panic!("no screen: {error}")` is not. Never put a secret in a fixed text.
- `main` keeps `Sleep`. `sleep.shutdown(..)` waits until all applications agree. This version of the
  library cannot sleep yet, and answers `StayAwake::NotAllowed`.
