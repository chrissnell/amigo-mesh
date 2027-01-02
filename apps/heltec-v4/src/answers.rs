//! A small application, for trying out a node: it answers the texts `ping` and `battery`.
//!
//! It needs one subscription and one send.

use core::fmt::Write;

use amigo_mesh::handle::{Filter, Mesh, Outgoing, Sender, SubscribeError};
use heapless::String;

/// Every other text is left alone. Otherwise two of these nodes would answer each other for ever.
pub async fn run(mesh: Mesh) -> Result<(), SubscribeError> {
    let mut texts = mesh.subscribe(Filter::text().direct())?;
    loop {
        mesh.can_sleep(None);
        let message = texts.next().await;
        let Sender::Node(key) = message.sender() else {
            continue;
        };
        if let Some(answer) = answer(message.text(), mesh.status().battery_millivolts) {
            // Who did not get it can ask again.
            let _outcome = mesh.send_and_wait(Outgoing::text(key, &answer)).await;
        }
    }
}

fn answer(text: &str, battery_millivolts: Option<u16>) -> Option<String<32>> {
    let mut answer = String::new();
    let text = text.trim();
    let written = if text.eq_ignore_ascii_case("ping") {
        answer.write_str("pong")
    } else if text.eq_ignore_ascii_case("battery") {
        match battery_millivolts {
            Some(mv) => write!(answer, "{}.{:02} V", mv / 1000, mv % 1000 / 10),
            None => answer.write_str("unknown"),
        }
    } else {
        return None;
    };
    written.ok().map(|()| answer)
}
