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
  write any name.
- **Waiting is free, and a slow application hurts only itself.** If its queue is full, its oldest
  messages are dropped, and `missed` counts them. Signed commands are never dropped: their senders
  are told that the node is busy.
- **Everything except flash is lost at a restart**: queues, tickets, telemetry and messages held
  with `hold_until_heard`.
- **Use a port of your own.** See [the list of ports](../ports.md). The private ones, from
  `0xC000`, are good for a start.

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

fake.receive(Incoming::text(ANN, "hello"));
assert!(fake.run(app.as_mut()).is_pending()); // It waits for the outcome.
let sent = fake.take_sent();
assert_eq!(sent[0].text(), "got it");
fake.end(sent[0].id, Outcome::Failed(FailReason::NoAck));
```

Test at least these, because they happen: the normal case, `RadioFailed`, a full queue, and a
restart while a message is on its way. For a restart, drop the application and use
`FakeMesh::restart`. The examples have all four.
