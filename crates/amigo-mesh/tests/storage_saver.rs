//! Saving while the node runs: names of contacts, answers, and flash that stops working.

mod storage_common;

use amigo_core::event::{PersistClass, PersistError, RecordKey, RecordRef};
use amigo_core::settings::*;
use amigo_core::*;
use amigo_flash_mock::{Fault, MockFlash, Operation};
use amigo_mesh::storage::names::{MANY_NAMES, NAMES};
use amigo_mesh::storage::queue::{Flushed, StorageFault};
use amigo_mesh::storage::record::*;
use amigo_mesh::storage::saver::{MAX_OPEN, Notice, Value};
use amigo_proto::{Position, PublicKey};
use amigo_radio::Instant;
use embassy_futures::{block_on, poll_once};
use storage_common::node::*;

const LAZY: PersistClass = PersistClass::Lazy;

fn place(latitude: i32) -> Option<Position> {
    Some(Position {
        latitude,
        longitude: 2,
    })
}

// ---- Names ----

#[test]
fn name_survives_lazy_save() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        node.request_name(1, &meta(0x32, "Later", place(1)))
            .unwrap();
        let key = PublicKey([0x32; 32]);
        // The core keeps no copy, and has gone on since.
        let waiting = Some((b"Later".to_vec(), place(1)));
        assert_eq!(node.name(1, &key), waiting);
        let due = node.saver.next_due().unwrap();
        assert!(due >= Instant::from_micros(5 * 60 * 1_000_000));
        node.step_when_due();
        assert_eq!(node.answers.last().unwrap().1, Ok(()));
        assert_eq!(node.name(1, &key), waiting);
    });
    restart(&mut flash, |node| {
        node.put_contact(1, Some(contact(0x32, 1)));
        let saved = node.name(1, &PublicKey([0x32; 32]));
        assert_eq!(saved, Some((b"Later".to_vec(), place(1))));
    });
}

#[test]
fn full_name_queue_reports_error_and_next_advert_saves() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        let name = |row: u8| format!("Node {row}");
        for row in 0..NAMES as u8 - 1 {
            node.request_name(row, &meta(0x70 + row, &name(row), None))
                .unwrap();
            let hurry = usize::from(row) + 1 >= MANY_NAMES;
            assert_eq!(
                node.saver.next_due() == Some(node.time.now_for_test()),
                hurry
            );
        }
        node.request_name(7, &meta(0x77, &name(7), None)).unwrap();
        // Another row does not fit, and neither does a name that no advert can have.
        let token = node.token();
        let now = node.time.now_for_test();
        let key = RecordKey::ContactMeta(ContactRow(8));
        let extra = meta(0x78, "One more", None);
        let refused = node.saver.request(now, token, key, LAZY, Some(&extra));
        assert_eq!(refused, Err(PersistError::Full));
        // A newer one for a row that waits does.
        node.request_name(7, &meta(0x77, "Newer", None)).unwrap();
        assert_eq!(node.flush(), Flushed::Complete);
        assert_eq!(node.answers.len(), NAMES + 1);
        assert!(node.answers.iter().all(|(_, result)| result.is_ok()));
        // The next advert.
        node.request_name(6, &meta(0x78, "One more", None)).unwrap();
        node.flush();
        let found = node.name(6, &PublicKey([0x78; 32])).unwrap();
        assert_eq!(found.0, b"One more");
        assert_eq!(node.name(7, &PublicKey([0x77; 32])).unwrap().0, b"Newer");
        assert_eq!(node.name(3, &PublicKey([0x73; 32])).unwrap().0, b"Node 3");
    });
}

#[test]
fn names_that_cannot_be_copied_are_answered_with_an_error() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        let long = "x".repeat(MAX_CONTACT_NAME + 1);
        let refused = node.request_name(1, &meta(0x32, &long, None));
        assert_eq!(refused, Err(PersistError::Full));
        let longest = "x".repeat(MAX_CONTACT_NAME);
        node.request_name(1, &meta(0x32, &longest, None)).unwrap();
        // Too late: the core has been called since.
        let token = node.token();
        let now = node.time.now_for_test();
        let key = RecordKey::ContactMeta(ContactRow(1));
        let refused = node.saver.request(now, token, key, LAZY, None);
        assert_eq!(refused, Err(PersistError::Full));
        assert_eq!(node.flush(), Flushed::Complete);
        assert_eq!(node.answers.len(), 1);
    });
}

#[test]
fn reused_row_never_shows_old_name() {
    let mut flash = lived_in();
    let old = PublicKey([0x31; 32]);
    let new = PublicKey([0x32; 32]);
    restart(&mut flash, |node| {
        assert_eq!(node.name(0, &old).unwrap().0, b"Example");
        let mut next = contact(0x32, 300);
        next.meta = MetaDigest([1, 2, 3]);
        node.put_contact(0, Some(next));
        assert_eq!(node.name(0, &new), None);
        node.save(RecordKey::Contact(ContactRow(0))).unwrap();
        assert_eq!(node.name(0, &new), None);
    });
    restart(&mut flash, |node| {
        assert_eq!(node.name(0, &new), None);
        // So that the next advert is saved.
        let contact = node.state().contacts[0].clone().unwrap();
        assert_eq!((contact.key, contact.meta), (new, MetaDigest::NONE));
        node.request_name(0, &meta(0x32, "New", None)).unwrap();
        node.flush();
        assert_eq!(node.name(0, &new).unwrap(), (b"New".to_vec(), None));
        assert_eq!(node.name(0, &old), None);
    });
}

/// The flash still has the older name of the same node, so that alone does not show the loss.
#[test]
fn a_newer_name_that_was_lost_is_saved_with_the_next_advert() {
    let mut flash = lived_in();
    let digest = MetaDigest([1, 2, 3]);
    restart(&mut flash, |node| {
        let mut known = contact(0x31, 300);
        known.meta = digest;
        node.put_contact(0, Some(known));
        node.request_name(0, &meta(0x31, "Newer", None)).unwrap();
        node.save(RecordKey::Contact(ContactRow(0))).unwrap();
        // The power fails before the name is written.
    });
    restart(&mut flash, |node| {
        let mut known = node.state().contacts[0].clone().unwrap();
        assert_eq!(known.meta, MetaDigest::NONE);
        node.request_name(0, &meta(0x31, "Newer", None)).unwrap();
        node.flush();
        known.meta = digest;
        node.put_contact(0, Some(known));
        node.save(RecordKey::Contact(ContactRow(0))).unwrap();
    });
    restart(&mut flash, |node| {
        assert_eq!(node.state().contacts[0].as_ref().unwrap().meta, digest);
    });
}

#[test]
fn an_advert_without_a_position_keeps_the_old_one() {
    let mut flash = lived_in();
    let key = PublicKey([0x31; 32]);
    restart(&mut flash, |node| {
        // While the one with a position waits.
        node.request_name(0, &meta(0x31, "A", place(1))).unwrap();
        node.request_name(0, &meta(0x31, "B", None)).unwrap();
        assert_eq!(node.name(0, &key).unwrap(), (b"B".to_vec(), place(1)));
        node.flush();
        // After it was saved.
        node.request_name(0, &meta(0x31, "C", None)).unwrap();
        assert_eq!(node.name(0, &key).unwrap(), (b"C".to_vec(), place(1)));
        node.flush();
        assert_eq!(node.name(0, &key).unwrap(), (b"C".to_vec(), place(1)));
        // That of another node is not taken, neither from the queue nor from flash.
        node.request_name(0, &meta(0x32, "D", None)).unwrap();
        node.flush();
        let other = node.name(0, &PublicKey([0x32; 32])).unwrap();
        assert_eq!(other, (b"D".to_vec(), None));
        node.request_name(1, &meta(0x33, "E", place(5))).unwrap();
        node.request_name(1, &meta(0x34, "F", None)).unwrap();
        node.flush();
        let other = node.name(1, &PublicKey([0x34; 32])).unwrap();
        assert_eq!(other, (b"F".to_vec(), None));
    });
}

/// The name that arrives while the one before is written is not lost.
#[test]
fn a_name_replaced_while_it_is_saved_is_saved_too() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        node.request_name(0, &meta(0x31, "One", None)).unwrap();
        fail(&mut node.flash.borrow_mut(), Operation::Write, CONTACT);
        node.step_when_due();
        assert!(node.answers.is_empty());
        node.request_name(0, &meta(0x31, "Two", None)).unwrap();
        node.flash.borrow_mut().clear_faults();
        assert_eq!(node.flush(), Flushed::Complete);
        assert_eq!(node.answers.len(), 2);
    });
    restart(&mut flash, |node| {
        let name = node.name(0, &PublicKey([0x31; 32])).unwrap();
        assert_eq!(name.0, b"Two");
    });
}

// ---- Answers ----

#[test]
fn requests_that_follow_each_other_are_written_once() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        let tokens: Vec<_> = (0..MAX_OPEN as u8 - 1)
            .map(|number| {
                let name = format!("Name {number}");
                node.set(SettingOf::Name(IdentitySlot::Endpoint, &name));
                let token = node.token();
                let now = node.time.now_for_test();
                let class = PersistClass::Prompt;
                let key = RecordKey::Settings;
                node.saver.request(now, token, key, class, None).unwrap();
                token
            })
            .collect();
        node.step_when_due();
        assert_eq!(node.wanted, [Key::Core(RecordKey::Settings)]);
        for token in tokens {
            assert_eq!(node.answer(token), Some(Ok(())));
        }
    });
    restart(&mut flash, |node| {
        let name = &node.state().settings.identities[0].name;
        assert_eq!(name.as_str(), "Name 14");
    });
}

/// Answers that the loop has not taken yet count too, or some could be lost.
#[test]
fn no_more_requests_than_answers_that_fit() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        let key = RecordKey::ContactMeta(ContactRow(0));
        let name = meta(0x31, "Name", None);
        let now = node.time.now_for_test();
        for number in 0..MAX_OPEN {
            let token = node.token();
            let asked = node.saver.request(now, token, key, LAZY, Some(&name));
            asked.unwrap();
            if number == 7 {
                // Without taking the answers.
                node.saver.flush(now);
                assert!(block_on(node.saver.step(&node.time)));
            }
        }
        let token = node.token();
        let refused = node.saver.request(now, token, key, LAZY, Some(&name));
        assert_eq!(refused, Err(PersistError::Full));
        let mut answers = 0;
        loop {
            while let Some(notice) = node.saver.try_notice() {
                assert!(matches!(notice, Notice::Persisted { result: Ok(()), .. }));
                answers += 1;
            }
            if !block_on(node.saver.step(&node.time)) {
                break;
            }
        }
        assert_eq!(answers, MAX_OPEN);
    });
}

/// Like a power cut in the middle, but the node goes on.
#[test]
fn a_step_that_is_dropped_is_done_again() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        rename(node, "Second");
        let token = node.request(RecordKey::Settings);
        // It waits for the value.
        assert!(poll_once(node.saver.step(&node.time)).is_pending());
        rename(node, "Third");
        node.step_when_due();
        assert_eq!(node.answer(token), None);
        node.step_when_due();
        assert_eq!(node.answer(token), Some(Ok(())));
        assert_eq!(node.wanted.len(), 1);
    });
    restart(&mut flash, |node| {
        let name = &node.state().settings.identities[0].name;
        assert_eq!(name.as_str(), "Third");
    });
}

fn rename(node: &mut Node<'_>, name: &str) {
    node.set(SettingOf::Name(IdentitySlot::Endpoint, name));
}

#[test]
fn a_value_of_another_record_is_not_written() {
    let mut flash = lived_in();
    let old = restart(&mut flash, |node| {
        let old = node.state();
        let token = node.request(RecordKey::Signers);
        let mut step = std::pin::pin!(node.saver.step(&node.time));
        assert!(poll_once(step.as_mut()).is_pending());
        let wanted = Key::Core(RecordKey::Signers);
        assert_eq!(node.saver.try_notice(), Some(Notice::Wanted(wanted)));
        // Not asked for.
        let settings = Value::Core(RecordRef::Settings(&node.boot.settings));
        node.saver.supply(Key::Core(RecordKey::Settings), settings);
        assert!(poll_once(step.as_mut()).is_pending());
        // By mistake.
        node.saver.supply(wanted, settings);
        assert!(block_on(step));
        let answer = Notice::Persisted {
            token,
            result: Err(PersistError::Full),
        };
        assert_eq!(node.saver.try_notice(), Some(answer));
        old
    });
    restart(&mut flash, |node| {
        assert_eq!(node.state(), old);
        assert!(node.report.lost.is_empty());
    });
}

/// A client that is saved after the identity has changed has a secret of the new one.
#[test]
fn clients_are_saved_with_the_identity_that_they_belong_to() {
    let secret = Some(amigo_proto::SharedSecret([7; 32]));
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        for row in [0, 1] {
            let mut one = client(0x41 + row, 3);
            one.secret = secret.clone();
            node.put_client(row, Some(one));
        }
        node.save(RecordKey::Client(ClientRow(0))).unwrap();
        let private = std::array::from_fn(|i| if i < 32 { 0x50 } else { 0x61 });
        node.boot.keys[0] = IdentityKeys::from_private(&private).ok();
        node.save(ENDPOINT).unwrap();
        node.save(RecordKey::Client(ClientRow(1))).unwrap();
    });
    restart(&mut flash, |node| {
        let clients = node.state().clients;
        assert_eq!(clients[0].as_ref().unwrap().secret, None);
        assert_eq!(clients[1].as_ref().unwrap().secret, secret);
    });
}

// ---- Flash that no longer works ----

fn break_flash(flash: &mut MockFlash) {
    fail(flash, Operation::Write, ALL);
    fail(flash, Operation::Erase, ALL);
}

/// Nothing on the side of the loop waits for the flash, so the rest of the node goes on.
#[test]
fn dead_flash_keeps_transmitting() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        break_flash(&mut node.flash.borrow_mut());
        for round in 0..50 {
            let token = node.request(RecordKey::ClockMark);
            node.request_name(1, &meta(0x32, "Name", None)).ok();
            // Every answer comes, and after each step the loop has its turn.
            let mut steps = 0;
            while node.answer(token).is_none() {
                node.step_when_due();
                steps += 1;
                assert!(steps < 20, "round {round}");
            }
            assert_eq!(node.answer(token), Some(Err(PersistError::Flash)));
            assert_eq!(node.saver.fault(), Some(StorageFault::NoSaves));
        }
        // Reading still works.
        assert!(node.name(0, &PublicKey([0x31; 32])).is_some());
    });
}

#[test]
fn dead_flash_refuses_changes() {
    let mut flash = lived_in();
    let old = restart(&mut flash, |node| {
        let old = node.state();
        break_flash(&mut node.flash.borrow_mut());
        for key in [RecordKey::Settings, RecordKey::Access, RecordKey::Signers] {
            assert_eq!(node.save(key), Err(PersistError::Flash));
        }
        old
    });
    flash.clear_faults();
    restart(&mut flash, |node| assert_eq!(node.state(), old));
}

/// For a day, nothing asks for a restart, and failed saves are only tried every ten minutes.
#[test]
fn dead_flash_never_reboots() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        break_flash(&mut node.flash.borrow_mut());
        assert!(node.save(RecordKey::Settings).is_err());
        let day = Instant::from_micros(24 * 60 * 60 * 1_000_000);
        let mut steps = 0;
        while node.time.now_for_test() < day {
            node.step_when_due();
            steps += 1;
        }
        assert!(steps <= 24 * 6 * 3 + 3, "{steps} tries");
        assert_eq!(node.reset, None);
        assert_eq!(node.answers.len(), 1);
        assert_eq!(node.saver.fault(), Some(StorageFault::NoSaves));
        assert_eq!(node.flush(), Flushed::WithFailures);
    });
}

#[test]
fn flash_back_clears_fault() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        break_flash(&mut node.flash.borrow_mut());
        rename(node, "While broken");
        assert!(node.save(RecordKey::Settings).is_err());
        node.core.tables().signers.rows[0] = Some(signer(0x61, 6));
        assert!(node.save(RecordKey::Signers).is_err());
        node.flash.borrow_mut().clear_faults();
        // The first that succeeds brings all the others.
        let before = node.time.now_for_test();
        node.step_when_due();
        assert_eq!(node.saver.fault(), None);
        node.step_when_due();
        assert_eq!(node.saver.next_due(), None);
        let waited = node.time.now_for_test().as_micros() - before.as_micros();
        assert!(waited <= 10 * 60 * 1_000_000);
    });
    restart(&mut flash, |node| {
        let state = node.state();
        assert_eq!(state.settings.identities[0].name.as_str(), "While broken");
        assert_eq!(state.signers.rows[0], Some(signer(0x61, 6)));
    });
}

/// One of the two areas is enough for an answer, but not for peace.
#[test]
fn one_broken_area_raises_a_fault_and_is_completed_later() {
    for area in [CORE_A, CORE_B] {
        let mut flash = lived_in();
        restart(&mut flash, |node| {
            fail(&mut node.flash.borrow_mut(), Operation::Write, area.clone());
            rename(node, "Second");
            node.save(RecordKey::Settings).unwrap();
            assert_eq!(node.saver.fault(), Some(StorageFault::OneCopy));
            node.flash.borrow_mut().clear_faults();
            node.step_when_due();
            assert_eq!(node.saver.fault(), None);
            assert_eq!(node.saver.next_due(), None);
        });
        restart(&mut flash, |node| {
            assert_eq!(node.report, Default::default());
            let name = &node.state().settings.identities[0].name;
            assert_eq!(name.as_str(), "Second");
        });
    }
}

/// An old password in the third copy is a fault too.
#[test]
fn a_password_that_misses_the_third_copy_is_tried_again() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        fail(&mut node.flash.borrow_mut(), Operation::Write, GOOD);
        node.set(SettingOf::AdminPassword(IdentitySlot::Endpoint, "new one"));
        node.save(RecordKey::Access).unwrap();
        assert_eq!(node.saver.fault(), Some(StorageFault::OneCopy));
        node.flash.borrow_mut().clear_faults();
        node.step_when_due();
        assert_eq!(node.saver.fault(), None);
    });
    let a = read_raw(&mut flash, CORE_A, Key::Core(RecordKey::Access));
    let good = read_raw(&mut flash, GOOD, Key::Core(RecordKey::Access));
    assert!(a.is_some() && a == good);
}

/// What could not be repaired at the start is repaired later.
#[test]
fn repairs_that_failed_are_done_while_the_node_runs() {
    let mut flash = lived_in();
    flash.blank(CORE_B);
    flash.inject(Fault {
        operation: Operation::Erase,
        range: CORE_B,
        times: None,
    });
    restart(&mut flash, |node| {
        assert!(node.report.unsaved && !node.report.safe_mode);
        assert!(node.boot.keys[0].is_some());
        node.flash.borrow_mut().clear_faults();
        assert_eq!(node.flush(), Flushed::Complete);
        assert_eq!(node.saver.fault(), None);
    });
    // All but the format, which the next start writes.
    restart(&mut flash, |node| {
        assert!(!node.report.unsaved);
        assert_eq!(node.report.lost.as_slice(), []);
        assert_eq!(node.report.repaired, [0, 0]);
    });
    flash.blank(CORE_A);
    restart(&mut flash, |node| {
        assert!(node.report.lost.is_empty());
        assert!(node.state().clients[0].is_some());
    });
}

/// A new identity that is nowhere in flash would be another one after each start.
#[test]
fn an_identity_that_cannot_be_saved_is_not_used() {
    let mut flash = blank_chip();
    break_flash(&mut flash);
    restart(&mut flash, |node| {
        assert_eq!(node.boot.keys, [None, None]);
        assert!(node.report.unsaved);
    });
    flash.clear_faults();
    // One area is enough.
    fail(&mut flash, Operation::Write, CORE_A);
    let keys = restart(&mut flash, |node| node.boot.keys.clone());
    assert!(keys[0].is_some());
    flash.clear_faults();
    restart(&mut flash, |node| assert_eq!(node.boot.keys, keys));
}

/// Damage that appears while the node runs can cost a record. That must be seen.
#[test]
fn records_given_up_are_counted() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        assert_eq!(node.saver.given_up(), 0);
        let mut given_up = 0;
        for round in 0..400 {
            rename(node, &format!("Round {round}"));
            node.save(RecordKey::Settings).unwrap();
            if round == 20 {
                // Every page that holds older values of other records.
                for address in CORE_A.step_by(64) {
                    let mut flash = node.flash.borrow_mut();
                    if address % 4096 > 64 {
                        flash.flip_bit(address, 2);
                    }
                }
            }
            given_up = node.saver.given_up();
            if given_up > 0 {
                break;
            }
        }
        assert!(given_up > 0);
    });
    // The other area still has them.
    restart(&mut flash, |node| {
        assert_eq!(node.report.lost.as_slice(), []);
        assert!(node.state().clients[0].is_some());
    });
}

/// B first. Then after a cut in between, both areas say together which one is newer.
#[test]
fn core_area_b_is_written_first() {
    let flash = lived_in();
    for key in ALL_SINGLE {
        let mut flash = flash.clone();
        let before = flash.clone();
        flash.cut_power_at(amigo_flash_mock::Cut::Step(0));
        start(&mut flash, &Start::default(), |node| {
            assert!(node.save(key).is_err());
        });
        assert!(part(&flash, CORE_A) == part(&before, CORE_A));
        let interrupted = flash.interrupted().unwrap().1;
        assert!(CORE_B.contains(&interrupted));
    }
}

/// An advert can arrive while the name before it is being written.
#[test]
fn only_the_name_that_was_saved_is_forgotten() {
    let mut names = amigo_mesh::storage::names::NameQueue::new();
    let row = ContactRow(0);
    names.add(row, &meta(0x31, "One", None)).unwrap();
    let writing = names.get(row).unwrap().number();
    names.add(row, &meta(0x31, "Two", None)).unwrap();
    names.remove(writing);
    assert_eq!(names.get(row).unwrap().as_meta().name, b"Two");
    let second = names.get(row).unwrap().number();
    names.remove(second);
    assert!(names.is_empty());
}

/// Both sides as a node runs them, each woken only by the other.
#[test]
fn the_task_and_the_loop_wake_each_other() {
    let mut flash = lived_in();
    restart(&mut flash, |node| {
        rename(node, "Second");
        let tokens = [node.token(), node.token()];
        let mine = async {
            // The task is already waiting for something to do.
            embassy_futures::yield_now().await;
            for token in tokens {
                let now = node.time.now_for_test();
                let class = PersistClass::Prompt;
                let key = RecordKey::Settings;
                node.saver.request(now, token, key, class, None).unwrap();
                let wanted = Key::Core(key);
                assert_eq!(node.saver.next_notice().await, Notice::Wanted(wanted));
                let value = Value::Core(RecordRef::Settings(&node.boot.settings));
                node.saver.supply(wanted, value);
                let result = Ok(());
                let answer = Notice::Persisted { token, result };
                assert_eq!(node.saver.next_notice().await, answer);
            }
            assert_eq!(node.saver.flushed(), Flushed::Complete);
        };
        block_on(embassy_futures::select::select(
            node.saver.run(&node.time),
            mine,
        ));
    });
    restart(&mut flash, |node| {
        let name = &node.state().settings.identities[0].name;
        assert_eq!(name.as_str(), "Second");
    });
}

/// Memory of a node with the usual tables.
#[test]
fn the_saver_has_a_known_size() {
    use amigo_mesh::storage::driver::Simulated;
    use amigo_mesh::storage::flash::{CriticalSectionRawMutex, Partition};
    use amigo_mesh::storage::gate::AlwaysPermit;
    type Part<'a> = Partition<'a, CriticalSectionRawMutex, Simulated<MockFlash>, AlwaysPermit>;
    type Usual<'a> = amigo_mesh::storage::saver::Saver<CriticalSectionRawMutex, Part<'a>, 200, 400>;
    let size = size_of::<Usual<'_>>();
    println!("{size} bytes");
    assert!(size < 13_000, "{size}");
}
