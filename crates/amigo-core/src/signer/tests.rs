extern crate std;

use std::boxed::Box;
use std::vec;
use std::vec::Vec;

use super::*;
use crate::app::tests::{PORT, Pair, Saves, Seen, opened};
use crate::core::tests::{BUILD_TIME, Node, boot, keys, relaying, take_calls};
use crate::event::{Body, Destination, Event, SendOptions, SendRequest};
use crate::pipeline::tests::sealed;
use crate::types::{IdentityKeys, SendToken, TimeSource};

const T: u32 = BUILD_TIME.0 + 1000;

fn listed(key: &PublicKey, source: SignerSource) -> SignerList {
    let mut list = SignerList::EMPTY;
    list.rows[0] = Some(SignerRow {
        key: *key,
        source,
        removed: false,
        last_number: 0,
        last_signature: [0; 4],
    });
    list
}

/// Node 0 is a signer of node 1.
fn pair() -> Pair {
    pair_of([1, 2])
}

fn pair_of(n: [u8; 2]) -> Pair {
    let mut pair = Pair::new(n);
    let list = listed(pair.keys[0].public(), SignerSource::Operator);
    pair.set_signers(1, list);
    pair
}

fn command(pair: &Pair, tag: u32, number: u32) -> Request<'static> {
    Request {
        number: Some(number),
        ..pair.request(tag, b"on")
    }
}

/// Everything in the packet of a command, signed for node 1.
fn signed(pair: &Pair, request: &Request<'_>) -> Vec<u8> {
    let [from, to] = &pair.keys;
    signed_by(from, to.public(), request)
}

fn signed_by(from: &IdentityKeys, to: &PublicKey, request: &Request<'_>) -> Vec<u8> {
    let bytes = request.signed_bytes(to, from.public()).unwrap();
    let signature = from.sign(&[bytes.as_slice()]);
    [request.encode().unwrap().as_slice(), &signature.0].concat()
}

fn give(pair: &mut Pair, request: &Request<'_>) {
    let plain = signed(pair, request);
    pair.forge(PayloadType::Req, &plain);
}

fn row(pair: &Pair) -> SignerRow {
    pair.disk[1].rows[0].unwrap()
}

/// The trust in each delivery, and the statuses that were sent.
fn result(pair: &mut Pair) -> (Vec<Trust>, Vec<Status>) {
    let got = pair.got().into_iter().map(|got| got.trust).collect();
    (got, pair.statuses(1))
}

fn nothing() -> (Vec<Trust>, Vec<Status>) {
    (vec![], vec![])
}

fn only(status: Status) -> (Vec<Trust>, Vec<Status>) {
    (vec![], vec![status])
}

fn carried_out() -> (Vec<Trust>, Vec<Status>) {
    (vec![Trust::Signed], vec![Status::Received])
}

const ON: Body<'static> = Body::Signed {
    port: PORT,
    bytes: b"on",
    want_reply: false,
};

/// Changes the list like a command, and returns how it began and whether it has ended.
fn change(pair: &mut Pair, what: SignerEdit<'_>) -> (Result<(), CommandError>, bool) {
    take_calls();
    let node = &mut pair.nodes[1];
    let (result, actions) = node.with(|ctx| edit(ctx, CommandId(1), what));
    for action in actions {
        let Action::Persist { token, key, .. } = action else {
            panic!("{action:?}");
        };
        pair.held.push((1, token, key));
        if pair.saves != Saves::Wait {
            pair.finish_save(true);
        }
    }
    pair.run_secs(2);
    (result, take_calls().contains(&"command::on_done"))
}

// ---- The way of a command ----

#[test]
fn signed_command_is_carried_out() {
    for n in [[1, 2], [2, 1]] {
        let mut pair = pair_of(n);
        pair.send(0, ON);
        pair.run_secs(5);
        assert_eq!(pair.take(0), [Seen::Ended(Outcome::Delivered)]);
        assert_eq!(result(&mut pair), carried_out());
        assert!(row(&pair).last_number >= BUILD_TIME.0);
        let saves = pair.persisted.iter();
        let saves = saves.filter(|(node, key, _)| (*node, *key) == (1, RecordKey::Signers));
        let classes: Vec<_> = saves.map(|(.., class)| *class).collect();
        assert_eq!(classes, [PersistClass::Critical]);
    }
}

#[test]
fn signed_command_is_answered() {
    let mut pair = pair();
    let body = Body::Signed {
        port: PORT,
        bytes: b"on",
        want_reply: true,
    };
    pair.send(0, body);
    pair.run_secs(3);
    let got = pair.got();
    assert_eq!(got[0].trust, Trust::Signed);
    pair.reply(got[0].reply.unwrap(), b"done");
    pair.run_secs(2);
    let answer = Seen::Answer {
        bytes: b"done".to_vec(),
        more: false,
    };
    assert_eq!(pair.take(0), [answer]);
}

/// Nothing may be delivered before the save, and no answer can be given.
#[test]
fn command_waits_for_its_save() {
    let mut pair = pair();
    pair.saves = Saves::Wait;
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    pair.run_secs(60);
    assert_eq!((pair.held.len(), result(&mut pair)), (1, nothing()));
    let waiting = pair.nodes[1].with(|ctx| ctx.m.signer.commands[0].unwrap());
    assert!(!pair.nodes[1].core.awaits_reply(waiting.0.reply));
    // Its repeat waits too, and another command gets no place.
    let mut again = signed(&pair, &first);
    envelope::set_attempt(&mut again, 1);
    pair.forge(PayloadType::Req, &again);
    assert_eq!(result(&mut pair), nothing());
    let second = command(&pair, T + 1, 11);
    give(&mut pair, &second);
    assert_eq!(result(&mut pair), only(Status::Busy));
    pair.finish_save(true);
    pair.run_secs(1);
    assert_eq!(result(&mut pair), carried_out());
    assert_eq!(row(&pair).last_number, 10);
}

#[test]
fn power_cut_before_persisted() {
    let mut pair = pair();
    pair.saves = Saves::Wait;
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    assert_eq!(pair.held.len(), 1);
    pair.reboot(1);
    pair.saves = Saves::Work;
    assert_eq!(result(&mut pair), nothing());
    // Nothing was carried out, so the sender's next attempt is.
    give(&mut pair, &first);
    assert_eq!(result(&mut pair), carried_out());
}

#[test]
fn power_cut_after_persisted() {
    let mut pair = pair();
    pair.saves = Saves::Wait;
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    pair.finish_save(false);
    pair.reboot(1);
    pair.saves = Saves::Work;
    // It is lost, but it is never carried out twice. The signer learns that it was accepted.
    give(&mut pair, &first);
    assert_eq!(result(&mut pair), only(Status::Repeat));
}

#[test]
fn save_fails() {
    let mut pair = pair();
    pair.saves = Saves::Fail;
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    assert_eq!(result(&mut pair), only(Status::Busy));
    assert_eq!((pair.pending(1), row(&pair).last_number), (0, 0));
    assert_eq!(in_use(&mut pair).rows[0].unwrap().last_number, 0);
    pair.saves = Saves::Work;
    let mut again = signed(&pair, &first);
    envelope::set_attempt(&mut again, 1);
    pair.forge(PayloadType::Req, &again);
    assert_eq!(result(&mut pair), carried_out());
}

fn in_use(pair: &mut Pair) -> SignerList {
    pair.nodes[1].with(|ctx| *ctx.signers).0
}

/// Node 1 has a second signer, who is not one of the two nodes.
fn second_signer(pair: &mut Pair) -> IdentityKeys {
    let other = keys(5);
    let mut list = pair.disk[1];
    list.rows[1] = Some(SignerRow {
        key: *other.public(),
        ..list.rows[0].unwrap()
    });
    pair.set_signers(1, list);
    other
}

fn give_second(pair: &mut Pair, from: &IdentityKeys, tag: u32, number: u32) {
    let to = *pair.keys[1].public();
    let request = Request {
        from_greater: envelope::is_greater(from.public(), &to),
        ..command(pair, tag, number)
    };
    let payload = sealed(from, &to, &signed_by(from, &to, &request));
    pair.hear_payload(1, PayloadType::Req, &payload);
    pair.run_secs(1);
}

/// Two signers at once: a save that fails takes nothing from the other one.
#[test]
fn each_save_has_one_command() {
    let mut pair = pair();
    let other = second_signer(&mut pair);
    pair.saves = Saves::Wait;
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    give_second(&mut pair, &other, T, 20);
    assert_eq!(pair.held.len(), 1, "the second waits for the first");
    pair.saves = Saves::FailOnce;
    pair.finish_save(true);
    pair.run_secs(2);
    let got: Vec<_> = pair.got().into_iter().map(|got| got.trust).collect();
    assert_eq!(got, [Trust::Signed]);
    let numbers = pair.disk[1]
        .rows
        .map(|row| row.map_or(0, |row| row.last_number));
    assert_eq!(numbers[..2], [0, 20]);
}

/// The place of a command is taken from the start of its save.
#[test]
fn commands_being_saved_count_for_the_room() {
    let mut pair = pair();
    let other = second_signer(&mut pair);
    pair.listen(1, PORT, Some(1), false);
    pair.saves = Saves::Wait;
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    give_second(&mut pair, &other, T, 20);
    let taken = |ctx: &mut Ctx<'_, '_>| ctx.m.signer.commands.map(|row| row.is_some());
    assert_eq!(pair.nodes[1].with(taken).0[..2], [true, false]);
}

/// Both wait for the check of their signature when the first one is accepted.
#[test]
fn two_attempts_in_the_queue() {
    let mut pair = pair();
    let first = command(&pair, T, 10);
    let mut plain = signed(&pair, &first);
    for attempt in 0..2 {
        envelope::set_attempt(&mut plain, attempt);
        let frame = frame_to_node(&pair, &plain);
        assert_eq!(pair.nodes[1].hear(&frame), []);
    }
    pair.run_secs(1);
    let twice = vec![Status::Received; 2];
    assert_eq!(result(&mut pair), (vec![Trust::Signed], twice));
}

/// A command from node 0, straight from a neighbour.
fn frame_to_node(pair: &Pair, plain: &[u8]) -> Vec<u8> {
    let payload = sealed(&pair.keys[0], pair.keys[1].public(), plain);
    [&[0x02, 0], &payload[..]].concat()
}

// ---- What is refused ----

#[test]
fn old_numbers_are_not_carried_out() {
    let mut pair = pair();
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    assert_eq!(result(&mut pair), carried_out());
    // Both are old: it can only be a copy.
    for (tag, number) in [(T - 1, 9), (T - 1, 10), (T, 9)] {
        let old = command(&pair, tag, number);
        let mut plain = signed(&pair, &old);
        if tag == T {
            // Otherwise it would be a repeat of the first.
            pair.nodes[1].with(crate::app::tests::forget_answers);
        }
        envelope::set_attempt(&mut plain, 1);
        pair.forge(PayloadType::Req, &plain);
        assert_eq!(result(&mut pair), nothing(), "{tag} {number}");
    }
    // A signer whose clock is right and whose number is not.
    for number in [9, 10] {
        let low = Request {
            data: b"off",
            ..command(&pair, T + number, number)
        };
        give(&mut pair, &low);
        assert_eq!(result(&mut pair), only(Status::Stale));
    }
    // The command itself, in a new packet.
    let same = command(&pair, T + 50, 10);
    give(&mut pair, &same);
    assert_eq!(result(&mut pair), only(Status::Repeat));
}

#[test]
fn new_number_counts_even_with_an_old_time() {
    let mut pair = pair();
    for (tag, number) in [(T, 10), (T - 500, 11)] {
        let one = command(&pair, tag, number);
        give(&mut pair, &one);
        assert_eq!(result(&mut pair), carried_out());
    }
}

fn bad_signatures(pair: &Pair) -> u32 {
    pair.nodes[1].dropped(DropReason::BadSignature)
}

/// Somebody who knows the secret, but not the private key, gains nothing.
fn is_refused(change: impl Fn(&Pair, &mut Request<'static>)) {
    let mut pair = pair();
    pair.listen(1, Port(21), Some(4), false);
    let first = command(&pair, T, 10);
    let plain = signed(&pair, &first);
    let mut other = first;
    change(&pair, &mut other);
    let signature = &plain[plain.len() - 64..];
    let forged = [other.encode().unwrap().as_slice(), signature].concat();
    pair.forge(PayloadType::Req, &forged);
    assert_eq!(result(&mut pair), nothing());
    assert_eq!((bad_signatures(&pair), row(&pair).last_number), (1, 0));
}

#[test]
fn moved_to_other_port() {
    is_refused(|_, request| request.port = Port(21));
}

#[test]
fn changed_contents_refused() {
    is_refused(|_, request| request.number = Some(11));
    is_refused(|_, request| request.data = b"of");
    is_refused(|_, request| request.want_reply = true);
}

#[test]
fn moved_to_other_node() {
    let mut pair = pair();
    let first = command(&pair, T, 10);
    let plain = signed_by(&pair.keys[0], keys(9).public(), &first);
    pair.forge(PayloadType::Req, &plain);
    assert_eq!(result(&mut pair), nothing());
    assert_eq!(bad_signatures(&pair), 1);
}

/// The type of a packet is not protected, so a command can be sent again as an answer, and the
/// other way round.
#[test]
fn replayed_as_response() {
    let mut pair = pair();
    let first = command(&pair, T, 10);
    let plain = signed(&pair, &first);
    for kind in [
        PayloadType::Response,
        PayloadType::Path,
        PayloadType::TxtMsg,
    ] {
        pair.forge(kind, &plain);
        assert_eq!(result(&mut pair), nothing(), "{kind:?}");
    }
    assert_eq!(row(&pair).last_number, 0);
}

#[test]
fn unlisted_signer() {
    let mut pair = Pair::new([1, 2]);
    pair.send(0, ON);
    pair.run_secs(3);
    let refused = Outcome::Failed(FailReason::Refused);
    assert_eq!(pair.take(0), [Seen::Ended(refused)]);
    assert_eq!(pair.got(), []);
}

#[test]
fn no_place_for_commands() {
    for (room, status) in [(None, Status::NoListener), (Some(0), Status::Busy)] {
        let mut pair = pair();
        pair.listen(1, PORT, room, false);
        let first = command(&pair, T, 10);
        give(&mut pair, &first);
        assert_eq!(result(&mut pair), only(status));
        assert_eq!(row(&pair).last_number, 0, "the number is not used up");
    }
}

/// Counted down for each command, until the next event.
#[test]
fn room_of_a_port_is_used_up() {
    let mut pair = pair();
    pair.listen(1, PORT, Some(2), false);
    for (i, expected) in (1..).zip([carried_out(), carried_out(), only(Status::Busy)]) {
        let one = command(&pair, T + i, i);
        give(&mut pair, &one);
        assert_eq!(result(&mut pair), expected);
    }
    pair.listen(1, PORT, Some(1), false);
    let next = command(&pair, T + 4, 4);
    give(&mut pair, &next);
    assert_eq!(result(&mut pair), carried_out());
}

#[test]
fn application_stops_during_the_save() {
    let mut pair = pair();
    pair.saves = Saves::Wait;
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    pair.listen(1, PORT, None, true);
    pair.finish_save(true);
    pair.run_secs(1);
    assert_eq!(result(&mut pair), only(Status::NoListener));
}

/// Checks are slow, so wrong ones must not crowd out the rest for long.
#[test]
fn signature_flood() {
    let mut pair = pair();
    for i in 0..40 {
        let one = command(&pair, T + i, 10 + i);
        let mut plain = signed(&pair, &one);
        let last = plain.len() - 1;
        plain[last] ^= 1;
        pair.forge(PayloadType::Req, &plain);
    }
    assert_eq!(result(&mut pair), nothing());
    assert_eq!(bad_signatures(&pair), 40);
    let good = command(&pair, T, 10);
    give(&mut pair, &good);
    assert_eq!(result(&mut pair), carried_out());
}

// ---- Numbers that are too low ----

#[test]
fn stale_number_is_told_with_a_signature() {
    for n in [[1, 2], [2, 1]] {
        let mut pair = pair_of(n);
        let high = command(&pair, T, BUILD_TIME.0 + 5000);
        give(&mut pair, &high);
        assert_eq!(result(&mut pair), carried_out());
        // Its own number comes from the clock, and is lower.
        pair.run_secs(1100);
        pair.send(0, ON);
        pair.run_secs(5);
        let last = BUILD_TIME.0 + 5000;
        let stale = Outcome::Failed(FailReason::Stale { last });
        assert_eq!(pair.take(0), [Seen::Ended(stale)]);
        assert_eq!(result(&mut pair), only(Status::Stale));
        pair.send(0, ON);
        pair.run_secs(5);
        assert_eq!(pair.take(0), [Seen::Ended(Outcome::Delivered)]);
        assert_eq!(result(&mut pair).0, [Trust::Signed]);
        assert_eq!(row(&pair).last_number, last + 1);
    }
}

#[test]
fn forged_stale_ignored() {
    let mut pair = pair();
    // Nothing of node 0 arrives, so only the forged answers do.
    pair.lost = Box::new(|_, _| true);
    pair.send(0, ON);
    pair.run(Duration::from_millis(500));
    let secret = pair.keys[0].exchange(pair.keys[1].public()).unwrap();
    let frame = pair.air[0].1.clone();
    let sent = opened(&secret, &Packet::parse(&frame).unwrap());
    let tag = u32::from_le_bytes(*sent.first_chunk().unwrap());
    let [signer, node] = [0, 1].map(|i| *pair.keys[i].public());
    let good = |tag, port| {
        let bytes = Stale::signed_bytes(&node, &signer, port, tag, u32::MAX - 1).unwrap();
        pair.keys[1].sign(&[bytes.as_slice()])
    };
    // No signature, of another request, and of another port.
    let signatures = [Signature([1; 64]), good(tag + 1, PORT), good(tag, Port(21))];
    for signature in signatures {
        let data = [&(u32::MAX - 1).to_le_bytes()[..], &signature.0].concat();
        let reply = envelope::Reply {
            tag,
            status: Status::Stale,
            more: false,
            data: &data,
        };
        let plain = reply.encode().unwrap();
        pair.forge_to(0, PayloadType::Response, plain.as_slice());
        assert_eq!(pair.take(0), []);
    }
    assert_eq!(pair.nodes[0].dropped(DropReason::BadSignature), 3);
    pair.run_secs(120);
    let no_reply = Outcome::Failed(FailReason::NoReply);
    assert_eq!(pair.take(0), [Seen::Ended(no_reply)]);
}

/// 64 bytes of path leave the least room for an answer.
#[test]
fn stale_reply_fits_full_path() {
    use crate::send::tests::rx;
    use amigo_proto::{PathBuf, PathRef};

    let mut pair = pair();
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    result(&mut pair);
    let bytes: Vec<u8> = (1..=63).collect();
    let path = PathRef::parse(63, &bytes).unwrap();
    let key = *pair.keys[0].public();
    let low = command(&pair, T + 1, 9);
    let (slot, _) = pair.nodes[1].with(|ctx| {
        let peer = Peer {
            key,
            contact: ctx.contacts.find(&key),
            client: None,
            own: None,
        };
        tell_stale(ctx, &rx(true, path), &peer, &low, 10)
    });
    assert!(slot.is_some());
    pair.run_secs(2);
    let frame = pair.air.iter().rev().find(|(from, _)| *from == 1).unwrap();
    let secret = pair.keys[0].exchange(pair.keys[1].public()).unwrap();
    let packet = Packet::parse(&frame.1).unwrap();
    assert_eq!(packet.payload_type, PayloadType::Path);
    let data = opened(&secret, &packet);
    let answer = PathReturn::parse(&data).unwrap();
    assert_eq!(PathBuf::from(answer.path).as_ref().as_bytes(), bytes);
    let reply = envelope::Reply::parse(answer.response().unwrap()).unwrap();
    let stale = Stale::parse(reply.data).unwrap();
    let node = pair.keys[1].public();
    let bytes = Stale::signed_bytes(node, &key, PORT, T + 1, 10).unwrap();
    assert!(crate::crypto::verify(
        node,
        &[bytes.as_slice()],
        &stale.signature
    ));
}

/// Relays drop a packet that they have seen, also if the last one got lost behind them.
#[test]
fn repeated_stale_answer_is_another_packet() {
    use crate::send::tests::rx;
    use amigo_proto::PathRef;

    for flood in [true, false] {
        let mut pair = pair();
        let first = command(&pair, T, 10);
        give(&mut pair, &first);
        result(&mut pair);
        pair.air.clear();
        let key = *pair.keys[0].public();
        let low = command(&pair, T + 1, 9);
        for _ in 0..2 {
            pair.nodes[1].with(|ctx| {
                let peer = Peer {
                    key,
                    contact: ctx.contacts.find(&key),
                    client: None,
                    own: None,
                };
                let path = PathRef::parse(0, &[]).unwrap();
                tell_stale(ctx, &rx(flood, path), &peer, &low, 10)
            });
            pair.run_secs(5);
        }
        let secret = pair.keys[0].exchange(pair.keys[1].public()).unwrap();
        let sent = pair.air.iter().filter(|(from, _)| *from == 1);
        let answers: Vec<_> = sent
            .map(|(_, frame)| {
                let packet = Packet::parse(frame).unwrap();
                let data = opened(&secret, &packet);
                let data = match packet.payload_type {
                    PayloadType::Path => PathReturn::parse(&data).unwrap().response().unwrap(),
                    _ => &data,
                };
                let reply = envelope::Reply::parse(data).unwrap();
                (frame.clone(), Stale::parse(reply.data).unwrap())
            })
            .collect();
        assert_eq!(answers.len(), 2);
        assert_ne!(answers[0].0, answers[1].0);
        assert_eq!(answers[0].1, answers[1].1, "the same answer");
    }
}

/// A node that lies about its last number harms only the numbers that are for it.
#[test]
fn numbers_are_separate_for_each_node() {
    let mut pair = Pair::new([1, 2]);
    let liar = PublicKey([7; 32]);
    let honest = PublicKey([8; 32]);
    let node = &mut pair.nodes[0];
    let next = |node: &mut Node, to| node.with(|ctx| next_number(ctx, to, EpochSecs(100))).0;
    let outcome = node.with(|ctx| learn(ctx, &liar, u32::MAX)).0;
    let last = u32::MAX;
    assert_eq!(outcome, Outcome::Failed(FailReason::Stale { last }));
    assert_eq!(next(node, &liar), u32::MAX);
    assert_eq!(next(node, &honest), 100);
    node.with(|ctx| learn(ctx, &honest, 500));
    assert_eq!([next(node, &honest), next(node, &honest)], [501, 502]);
    // An older answer changes nothing.
    node.with(|ctx| learn(ctx, &honest, 400));
    assert_eq!(next(node, &honest), 503);
}

// ---- The list ----

fn pinned(pair: &mut Pair, key: &PublicKey) -> [Option<bool>; 2] {
    let find = |ctx: &mut Ctx<'_, '_>| {
        IdentitySlot::ALL.map(|slot| {
            let id = ctx.clients.find(slot, key)?;
            ctx.clients.get(id).map(|row| row.secret.is_some())
        })
    };
    pair.nodes[1].with(find).0
}

#[test]
fn added_signer_can_give_commands() {
    let mut pair = Pair::new([1, 2]);
    let key = *pair.keys[0].public();
    assert_eq!(change(&mut pair, SignerEdit::Add(&key)), (Ok(()), true));
    assert_eq!(row(&pair).source, SignerSource::Operator);
    assert_eq!(pinned(&mut pair, &key), [Some(true); 2]);
    pair.send(0, ON);
    pair.run_secs(3);
    assert_eq!(result(&mut pair), carried_out());
    // Once more changes nothing.
    let before = row(&pair);
    assert_eq!(change(&mut pair, SignerEdit::Add(&key)), (Ok(()), true));
    assert_eq!(row(&pair), before);
}

#[test]
fn pins_come_back_after_a_restart() {
    let mut pair = pair();
    let key = *pair.keys[0].public();
    assert_eq!(pinned(&mut pair, &key), [Some(true); 2]);
    pair.reboot(1);
    assert_eq!(pinned(&mut pair, &key), [Some(true); 2]);
}

#[test]
fn keys_that_cannot_be_signers() {
    let mut pair = Pair::new([1, 2]);
    let own = *pair.keys[1].public();
    let relay = *keys(99).public();
    for key in [own, relay] {
        let refused = (Err(CommandError::NotAllowed), false);
        assert_eq!(change(&mut pair, SignerEdit::Add(&key)), refused);
    }
    // No secret comes from it.
    let bad = PublicKey([0; 32]);
    let (result, ended) = change(&mut pair, SignerEdit::Add(&bad));
    assert!(result.is_err() || ended);
    assert_eq!(pair.disk[1], SignerList::EMPTY);
    assert_eq!(in_use(&mut pair), SignerList::EMPTY);
    assert_eq!(pinned(&mut pair, &bad), [None; 2]);
}

/// With only one free row for two identities, none is left behind.
#[test]
fn no_row_for_the_second_identity() {
    let mut pair = Pair::new([1, 2]);
    pair.nodes[1].with(|ctx| {
        for n in 1..4 {
            ctx.clients
                .pin(IdentitySlot::Relay, &PublicKey([n; 32]))
                .unwrap();
        }
    });
    let key = *pair.keys[0].public();
    let full = (Err(CommandError::Full), false);
    assert_eq!(change(&mut pair, SignerEdit::Add(&key)), full);
    assert_eq!(pinned(&mut pair, &key), [None; 2]);
}

#[test]
fn failed_save_of_a_new_signer_leaves_nothing() {
    let mut pair = Pair::new([1, 2]);
    pair.saves = Saves::Fail;
    let key = *pair.keys[0].public();
    assert_eq!(change(&mut pair, SignerEdit::Add(&key)), (Ok(()), true));
    assert_eq!(in_use(&mut pair), SignerList::EMPTY);
    assert_eq!(pinned(&mut pair, &key), [None; 2]);
}

#[test]
fn removed_signer() {
    let mut pair = pair();
    let key = *pair.keys[0].public();
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    result(&mut pair);
    let remove = SignerEdit::Remove(&key.0[..4]);
    assert_eq!(change(&mut pair, remove), (Ok(()), true));
    let left = row(&pair);
    assert_eq!((left.removed, left.last_number), (true, 10));
    assert_eq!(pinned(&mut pair, &key), [None; 2]);
    let next = command(&pair, T + 1, 11);
    give(&mut pair, &next);
    assert_eq!(result(&mut pair), only(Status::Refused));
}

#[test]
fn removed_signer_loses_a_waiting_command() {
    for clear in [false, true] {
        let mut pair = pair();
        let key = *pair.keys[0].public();
        pair.saves = Saves::Wait;
        let first = command(&pair, T, 10);
        give(&mut pair, &first);
        let (result_now, _) = change(&mut pair, SignerEdit::Remove(&key.0));
        assert_eq!(result_now, Ok(()));
        assert_eq!(
            pair.held.len(),
            1,
            "the edit waits for the save of the command"
        );
        pair.finish_save(true);
        pair.run_secs(1);
        pair.finish_save(true);
        pair.run_secs(1);
        assert_eq!(result(&mut pair), nothing());
        assert_eq!(pair.pending(1), 0);
        // The number was saved, so the command stays refused.
        assert_eq!((row(&pair).removed, row(&pair).last_number), (true, 10));
        pair.saves = Saves::Work;
        if clear {
            let clear = SignerEdit::Clear(&key.0);
            assert_eq!(change(&mut pair, clear), (Ok(()), true));
            assert_eq!(pair.disk[1], SignerList::EMPTY);
        }
    }
}

/// Its row changes while the signature is checked.
#[test]
fn removed_signer_loses_a_check() {
    let removed = |row: SignerRow| SignerRow {
        removed: true,
        ..row
    };
    let replaced = |row: SignerRow| SignerRow {
        key: *keys(5).public(),
        ..row
    };
    for change in [&removed as &dyn Fn(SignerRow) -> SignerRow, &replaced] {
        let mut pair = pair();
        let first = command(&pair, T, 10);
        let frame = frame_to_node(&pair, &signed(&pair, &first));
        assert_eq!(pair.nodes[1].hear(&frame), []);
        let held = pair.nodes[1].with(|ctx| ctx.jobs.held.values().iter().flatten().count());
        assert_eq!(held.0, 1);
        let rows = pair.disk[1].rows.map(|row| row.map(change));
        pair.nodes[1].with(|ctx| ctx.signers.rows = rows);
        pair.run_secs(1);
        assert_eq!(result(&mut pair), nothing());
        assert_eq!(bad_signatures(&pair), 0, "there was nothing to check");
    }
}

/// After the list was lost, numbers below the floor are refused for every signer.
#[test]
fn floor_counts_for_all() {
    let mut pair = pair();
    let list = SignerList {
        floor: 7,
        ..pair.disk[1]
    };
    pair.set_signers(1, list);
    for (number, expected) in [(7, only(Status::Stale)), (8, carried_out())] {
        let one = command(&pair, T + number, number);
        give(&mut pair, &one);
        assert_eq!(result(&mut pair), expected);
    }
}

#[test]
fn readded_signer_keeps_number() {
    let mut pair = pair();
    let key = *pair.keys[0].public();
    let first = command(&pair, T, 10);
    give(&mut pair, &first);
    result(&mut pair);
    assert_eq!(
        change(&mut pair, SignerEdit::Remove(&key.0)),
        (Ok(()), true)
    );
    assert_eq!(change(&mut pair, SignerEdit::Add(&key)), (Ok(()), true));
    assert_eq!((row(&pair).removed, row(&pair).last_number), (false, 10));
    let old = command(&pair, T + 1, 10);
    give(&mut pair, &old);
    assert_eq!(result(&mut pair).0, []);
}

/// What it has sent before is older than our clock.
#[test]
fn cleared_and_added_signer_starts_at_the_time() {
    let mut pair = pair();
    let key = *pair.keys[0].public();
    pair.send(0, ON);
    pair.run_secs(3);
    assert_eq!(result(&mut pair), carried_out());
    let number = row(&pair).last_number;
    for edit in [
        SignerEdit::Remove(&key.0),
        SignerEdit::Clear(&key.0),
        SignerEdit::Add(&key),
    ] {
        assert_eq!(change(&mut pair, edit), (Ok(()), true));
    }
    assert!(row(&pair).last_number > number);
    assert_eq!(pair.disk[1].floor, 0, "the others keep their numbers");
    let old = command(&pair, T, number);
    give(&mut pair, &old);
    assert_eq!(result(&mut pair), only(Status::Stale));
    pair.run_secs(1);
    pair.send(0, ON);
    pair.run_secs(3);
    assert_eq!(result(&mut pair), carried_out());
}

/// Its key left the code, was cleared from the list, and came back with a new program. The node has
/// lost its clock, and has only the saved mark.
#[test]
fn signer_that_comes_back_into_the_code() {
    let mut pair = pair();
    let key = *pair.keys[0].public();
    pair.send(0, ON);
    pair.run_secs(3);
    assert_eq!(result(&mut pair), carried_out());
    let number = row(&pair).last_number;

    let now = pair.nodes[1].now;
    let mut state = boot();
    state.keys = [Some(pair.keys[1].clone()), None];
    state.config.signers = Box::leak(Box::new([key]));
    state.time = None;
    let mark = state.clock_mark.time.0;
    pair.nodes[1] = Node::new(state);
    pair.nodes[1].now = now;
    pair.listen(1, PORT, Some(4), false);
    pair.run_secs(1);
    let old = command(&pair, T, number);
    give(&mut pair, &old);
    assert_eq!(result(&mut pair), only(Status::Stale));
    pair.take(0);

    // The mark is ahead of the time, so the first command only tells the signer where to go on.
    pair.run_secs(1);
    for expected in [
        Outcome::Failed(FailReason::Stale { last: mark }),
        Outcome::Delivered,
    ] {
        pair.send(0, ON);
        pair.run_secs(5);
        assert_eq!(pair.take(0), [Seen::Ended(expected)]);
    }
    assert_eq!(pair.got().len(), 1);
}

#[test]
fn added_signer_with_a_clock_that_is_behind() {
    let mut pair = Pair::new([1, 2]);
    let ahead = BUILD_TIME.0 + 50_000;
    let set = Event::TimeSet {
        time: EpochSecs(ahead),
        source: TimeSource::Gps,
    };
    pair.give(1, set);
    let key = *pair.keys[0].public();
    assert_eq!(change(&mut pair, SignerEdit::Add(&key)), (Ok(()), true));
    let last = row(&pair).last_number;
    assert!((ahead..ahead + 5).contains(&last), "{last}");
    pair.send(0, ON);
    pair.run_secs(5);
    let stale = Outcome::Failed(FailReason::Stale { last });
    assert_eq!(pair.take(0), [Seen::Ended(stale)]);
    pair.send(0, ON);
    pair.run_secs(5);
    assert_eq!(pair.take(0), [Seen::Ended(Outcome::Delivered)]);
    assert_eq!(pair.got().len(), 1);
    assert_eq!(row(&pair).last_number, last + 1);
}

#[test]
fn code_signer_not_removable() {
    let mut pair = Pair::new([1, 2]);
    let key = *pair.keys[0].public();
    pair.set_signers(1, listed(&key, SignerSource::Code));
    let refused = (Err(CommandError::NotAllowed), false);
    assert_eq!(change(&mut pair, SignerEdit::Remove(&key.0)), refused);
    let refused = (Err(CommandError::NotRemoved), false);
    assert_eq!(change(&mut pair, SignerEdit::Clear(&key.0)), refused);
    assert!(!row(&pair).removed);
}

#[test]
fn signers_by_the_start_of_a_key() {
    let mut pair = Pair::new([1, 2]);
    let mut list = listed(&PublicKey([1; 32]), SignerSource::Operator);
    let mut key = [1; 32];
    key[1] = 2;
    list.rows[3] = Some(SignerRow {
        key: PublicKey(key),
        ..list.rows[0].unwrap()
    });
    pair.nodes[1].with(|ctx| *ctx.signers = list);
    for (start, why) in [
        (&[9][..], CommandError::NotFound),
        (&[1], CommandError::Ambiguous),
    ] {
        assert_eq!(change(&mut pair, SignerEdit::Remove(start)).0, Err(why));
    }
    assert_eq!(change(&mut pair, SignerEdit::Remove(&[1, 2])).0, Ok(()));
    assert!(pair.disk[1].rows[3].unwrap().removed);
}

#[test]
fn full_list() {
    let mut pair = Pair::new([1, 2]);
    let row = listed(&PublicKey([1; 32]), SignerSource::Operator).rows[0].unwrap();
    let mut n = 0;
    let rows = [None; 8].map(|_: Option<SignerRow>| {
        n += 1;
        Some(SignerRow {
            key: PublicKey([n; 32]),
            removed: true,
            ..row
        })
    });
    let floor = BUILD_TIME.0 + 9000;
    let list = SignerList { rows, floor };
    pair.nodes[1].with(|ctx| *ctx.signers = list);
    let key = *pair.keys[0].public();
    let full = (Err(CommandError::Full), false);
    assert_eq!(change(&mut pair, SignerEdit::Add(&key)), full);
    assert_eq!(change(&mut pair, SignerEdit::Clear(&[3])), (Ok(()), true));
    assert_eq!(change(&mut pair, SignerEdit::Add(&key)), (Ok(()), true));
    let new = pair.disk[1].rows[2].unwrap();
    assert_eq!((new.key, new.last_number), (key, floor));
}

#[test]
fn one_change_at_a_time() {
    let mut pair = pair();
    pair.saves = Saves::Wait;
    let key = *pair.keys[0].public();
    assert_eq!(
        change(&mut pair, SignerEdit::Remove(&key.0)),
        (Ok(()), false)
    );
    let busy = (Err(CommandError::Busy), false);
    assert_eq!(change(&mut pair, SignerEdit::Remove(&key.0)), busy);
}

// ---- Text commands ----

#[test]
fn text_command_reaches_the_dispatcher_once() {
    let mut pair = pair();
    let line = Request {
        port: Port::ADMIN,
        data: b"ver",
        ..command(&pair, T, 10)
    };
    pair.saves = Saves::Wait;
    take_calls();
    give(&mut pair, &line);
    assert!(!take_calls().contains(&"command::on_line"));
    pair.saves = Saves::Work;
    pair.finish_save(true);
    pair.run_secs(1);
    let again = Request { tag: T + 1, ..line };
    give(&mut pair, &again);
    let calls = take_calls();
    let at = |name| calls.iter().position(|call| *call == name).unwrap();
    assert!(at("command::on_line") < at("trial::on_confirm"));
    let lines = calls.iter().filter(|call| **call == "command::on_line");
    assert_eq!(lines.count(), 1);
    assert_eq!(pair.got(), []);
    let answers = pair.answers(1);
    let [(T, Status::Reply, version, false), repeated] = &answers[..] else {
        panic!("{answers:?}");
    };
    assert_eq!(version, b" (Build: )");
    assert_eq!(*repeated, (T + 1, Status::Repeat, vec![], false));
}

/// Its client row is all that we know of it, and goes with the signer. The reply goes out before.
/// Here the removal is made directly, and the packet has another command, whose reply is ready
/// before the row goes. The simulator sends the real `signer remove`.
#[test]
fn signer_that_removes_itself_gets_the_reply() {
    let mut pair = pair();
    let other = second_signer(&mut pair);
    let key = *pair.keys[1].public();
    pair.saves = Saves::Wait;
    let line = Request {
        port: Port::ADMIN,
        data: b"set name a",
        from_greater: envelope::is_greater(other.public(), &key),
        ..command(&pair, T, 10)
    };
    let payload = sealed(&other, &key, &signed_by(&other, &key, &line));
    pair.hear_payload(1, PayloadType::Req, &payload);
    pair.finish_save(true);
    let asked = pair.nodes[1].with(|ctx| ctx.m.signer.asked[0].unwrap()).0;

    let what = SignerEdit::Remove(&other.public().0);
    let (result, actions) = pair.nodes[1].with(|ctx| edit(ctx, asked.id, what));
    assert_eq!(result, Ok(()));
    let [
        Action::Persist {
            token, key: list, ..
        },
    ] = actions[..]
    else {
        panic!("{actions:?}");
    };
    pair.held.insert(0, (1, token, list));
    pair.air.clear();
    pair.finish_save(true);
    pair.run_secs(2);

    assert!(pair.disk[1].rows[1].unwrap().removed);
    assert_eq!(pinned(&mut pair, other.public()), [None; 2]);
    let secret = other.exchange(&key).unwrap();
    let [(1, frame)] = &pair.air[..] else {
        panic!("{:?}", pair.air);
    };
    let data = opened(&secret, &Packet::parse(frame).unwrap());
    let reply = envelope::Reply::parse(&data).unwrap();
    assert_eq!(
        (reply.tag, reply.status, reply.data),
        (T, Status::Reply, &b"OK"[..])
    );
}

#[test]
fn text_command_has_to_be_text() {
    let mut pair = pair();
    let line = Request {
        port: Port::ADMIN,
        data: &[0xFF],
        ..command(&pair, T, 10)
    };
    give(&mut pair, &line);
    assert_eq!(result(&mut pair), only(Status::NoListener));
}

/// The reply that comes later, which is too long for one packet.
#[test]
fn late_reply_is_cut_between_characters() {
    let mut pair = pair();
    let first = Request {
        want_reply: true,
        ..command(&pair, T, 10)
    };
    give(&mut pair, &first);
    let handle = pair.got()[0].reply.unwrap();
    let text = "a\u{20AC}".repeat(40);
    pair.nodes[1].with(|ctx| {
        ctx.m.signer.asked[0] = Some(Asked {
            id: CommandId(7),
            row: handle.row,
            origin: Origin::Signed {
                signer: SignerId(0),
                identity: IdentitySlot::Endpoint,
            },
            number: 10,
        });
        on_command_done(ctx, CommandId(6), &Reply::new("other"));
        on_command_done(ctx, CommandId(7), &Reply::new(&text));
        on_command_done(ctx, CommandId(7), &Reply::new("twice"));
    });
    take_calls();
    pair.run_secs(2);
    let answers = pair.answers(1);
    let [(_, Status::Reply, data, more)] = &answers[..] else {
        panic!("{answers:?}");
    };
    let data = core::str::from_utf8(data).unwrap();
    assert!(text.starts_with(data));
    assert_eq!(*more, data.len() < text.len());
    assert!(take_calls().contains(&"trial::on_reply_sent"));
}

/// Another signer can get the row, and must not be taken for this one.
#[test]
fn cleared_signer_gets_no_late_reply() {
    let mut pair = pair();
    let key = *pair.keys[0].public();
    let first = Request {
        want_reply: true,
        ..command(&pair, T, 10)
    };
    give(&mut pair, &first);
    let handle = pair.got()[0].reply.unwrap();
    assert_eq!(
        change(&mut pair, SignerEdit::Remove(&key.0)),
        (Ok(()), true)
    );
    pair.nodes[1].with(|ctx| {
        ctx.m.signer.asked[0] = Some(Asked {
            id: CommandId(7),
            row: handle.row,
            origin: Origin::Signed {
                signer: SignerId(0),
                identity: IdentitySlot::Endpoint,
            },
            number: 10,
        });
    });
    assert_eq!(change(&mut pair, SignerEdit::Clear(&key.0)), (Ok(()), true));
    assert_eq!(pair.pending(1), 0);
    pair.nodes[1].with(|ctx| on_command_done(ctx, CommandId(7), &Reply::new("late")));
    pair.run_secs(10);
    assert_eq!(pair.statuses(1), []);
}

/// It needs no radio, and nobody can add one of our own keys as a signer.
#[test]
fn messages_to_our_own_other_identity() {
    let mut pair = Pair::new([1, 2]);
    // Its keys are the first two.
    let node = Node {
        now: pair.nodes[0].now,
        ..Node::new(relaying())
    };
    pair.nodes[0] = node;
    pair.listen(0, PORT, Some(4), false);
    let data = Body::Port {
        port: PORT,
        bytes: b"on",
        want_reply: false,
    };
    let key = *pair.keys[0].public();
    let refused = Outcome::Failed(FailReason::Refused);
    for (body, outcome, delivered) in [(data, Outcome::Delivered, 1), (ON, refused, 0)] {
        pair.give(
            0,
            Event::Send(SendRequest {
                token: SendToken(1),
                from: IdentitySlot::Relay,
                to: Destination::Contact(key),
                body,
                options: SendOptions::default(),
            }),
        );
        pair.run_secs(3);
        let seen = pair.take(0);
        assert!(seen.contains(&Seen::Ended(outcome)), "{seen:?}");
        let got = seen.iter().filter(|seen| matches!(seen, Seen::Got(_)));
        assert_eq!(got.count(), delivered, "{seen:?}");
    }
    assert!(pair.air.is_empty());
}
