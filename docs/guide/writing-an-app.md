# Writing an application

An application is a library with one `async` function. It gets a `Mesh`, and what it needs of the
hardware, from `main`. It does not know the board, and it can run on a computer.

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

There are three complete examples:

| Example | Shows |
|---|---|
| [`rgb-sign`](../../examples/rgb-sign/src/lib.rs) | Texts of one channel, signed commands with an answer, saved values |
| [`messenger`](../../examples/messenger/src/lib.rs) | A screen with contacts and channels, and what became of each message |
| [`sensor`](../../examples/sensor/src/lib.rs) | Reports that are kept until they have arrived, telemetry, a setting, sleep |

## Dependencies

An application needs `amigo-mesh`, and if it keeps records, `amigo-outbox`. For hardware it uses
traits: those of `embedded-hal-async`, such as `DelayNs`, or its own, such as `Panel` in
`rgb-sign`. The board implements them.

## Rules

- **Send reports to a contact, not to a channel.** Every relay in reach repeats a message in a
  channel, and nobody confirms it.
- **Look at the outcome.** `Delivered` means that the other node has the message. If its
  application must have done something with it, use `want_reply` and look at the answer.
- **The same message can come twice**, for example if the sender restarted before it saw the
  confirmation. Put a number in what must be counted once. Only signed commands come once.
- **For anything that a stranger must not do, use `Filter::from_admin`.** Anyone in a channel can
  write any name. Signed commands go only to such a subscription, and never to one without it.
- **Answer every command, also one that you refuse.** Its number is used up, and its sender only
  knows that it has arrived. That is why `from_admin` cannot be combined with `contact`: look at
  `sender`, and say no.
- **A confirmation does not mean that your filter let the message through.** The node confirms it as
  soon as an application receives texts, or data on this port.
- **A text from a room can be from any of its members.** `direct()` leaves them out.
- **Waiting is free, and read your queues.** If one is full, its oldest messages are dropped, and
  `missed` counts them. Signed commands stay as long as the subscription lives. When there is no
  room for another, its sender is told that the node is busy.
- **All applications on a device share the places** for subscriptions and for messages on their way.
  A message with `hold_until_heard` keeps its place for as long as it is held. Whoever writes `main`
  adds up what each application needs, and gives the sum to `Resources`. So say in your
  documentation how many subscriptions and messages you need at most.
- **Everything except flash is lost at a restart**: queues, tickets, telemetry and messages held
  with `hold_until_heard`.
- **Use a port of your own.** See [the list of ports](../ports.md). The private ones, from
  `0xC000`, are good for a start.

## Sending without waiting

`send_and_wait` can take a minute, and an application that waits for it reads no commands meanwhile.
If it must do both, let it keep the ticket and wait for everything in one place:

```rust
let mut report: Option<Ticket> = None;
loop {
    let ended = async {
        match &mut report {
            Some(ticket) => ticket.outcome().await,
            None => core::future::pending().await,
        }
    };
    match select(commands.next(), ended).await {
        Either::First(command) => {
            carry_out(&command).await;
            report = mesh.send(Outgoing::data(base, PORT, &state())).ok();
        }
        Either::Second(outcome) => {
            // Look at the outcome, and send again if it must arrive.
            report = None;
        }
    }
}
```

Dropping the old ticket does not stop its message. After `QueueFull` there is no ticket: try again
when `changes()` says that a send has ended.

## Tests

With the feature `fake`, `amigo-mesh` has a mesh without a radio. A test lets the application run,
and plays the rest of the world:

```toml
[dev-dependencies]
amigo-mesh = { version = "0.1", features = ["fake"] }
critical-section = { version = "1.2", features = ["std"] }
```

```rust
let mut fake = FakeMesh::new();
fake.add_contact(ANN, "Ann", NodeType::CHAT);
let mut app = pin!(run(fake.mesh()));
assert!(fake.run(app.as_mut()).is_pending()); // It waits for a text.

assert_eq!(fake.receive(Incoming::text(ANN, "hello")), SenderSees::Delivered);
assert!(fake.run(app.as_mut()).is_pending()); // It waits for the outcome.
let sent = fake.take_sent();
assert_eq!(sent[0].text(), "got it");
fake.end(sent[0].id, Outcome::Failed(FailReason::NoAck));
```

`receive` returns what the sender sees, which is worth a look: `NoListener` means that your filter
does not fit. The fake panics if a test does what a real mesh cannot, such as a message from
somebody who is not a contact. `FakeKv::hold` lets a save take time.

Test at least these, because they happen: the normal case, `RadioFailed`, a full queue, and a
restart while a message is on its way. For a restart, drop the application and use
`FakeMesh::restart`. The examples have all four.
