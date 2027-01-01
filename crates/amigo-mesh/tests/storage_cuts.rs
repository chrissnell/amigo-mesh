//! The power fails at every step of a change, and at every step of the repair after it. Each
//! record then has its old or its new value, and nothing else is different.

mod storage_common;

use amigo_core::event::{PersistClass, RecordKey};
use amigo_core::settings::*;
use amigo_core::*;
use amigo_flash_mock::MockFlash;
use amigo_mesh::storage::record::Key;
use amigo_mesh::storage::saver::ResetForm;
use storage_common::node::*;

/// Does `change` and saves `key`. Afterwards the whole state must be the old or the new one,
/// apart from the clock, which never goes back.
fn old_or_new(before: &MockFlash, key: RecordKey, change: impl Fn(&mut Node<'_>) + Sync) {
    let run = |flash: &mut MockFlash| {
        start(flash, &Start::default(), |node| {
            change(node);
            let _ = node.save(key);
        });
    };
    let state = |flash: &mut MockFlash| restart(flash, |node| node.state());
    let old = state(&mut before.clone());
    let mut after = before.clone();
    run(&mut after);
    let new = state(&mut after);
    assert_ne!(old, new);

    cut_everywhere(before, &Start::default(), run, |node| {
        assert!(!node.report.safe_mode && node.report.lost.is_empty());
        assert!(!node.report.unsaved || !node.flash.borrow().has_power());
        let mut found = node.state();
        assert!(found.clock.time >= old.clock.time);
        found.clock = old.clock;
        let new = State {
            clock: old.clock,
            ..new.clone()
        };
        assert!(found == old || found == new, "neither old nor new");
    });
}

/// Saves this until the next save begins a new page in both areas.
fn nearly_full(key: RecordKey) -> MockFlash {
    let mut flash = lived_in();
    for _ in 0..1000 {
        let mut next = flash.clone();
        let erases = next.stats().erases;
        restart(&mut next, |node| node.save(key).unwrap());
        if next.stats().erases - erases >= 2 {
            return flash;
        }
        flash = next;
    }
    panic!("no page was ever full");
}

fn rename(node: &mut Node<'_>) {
    node.set(SettingOf::Name(IdentitySlot::Endpoint, "Second"));
}

#[test]
fn cut_during_settings_save() {
    old_or_new(&lived_in(), RecordKey::Settings, rename);
}

#[test]
fn cut_during_settings_save_that_crosses_a_page() {
    old_or_new(
        &nearly_full(RecordKey::Settings),
        RecordKey::Settings,
        rename,
    );
}

/// The oldest page gives up values of every kind.
#[test]
fn cut_during_page_migration() {
    let flash = nearly_full(RecordKey::Replay);
    old_or_new(&flash, RecordKey::Signers, |node| {
        node.core.tables().signers.rows[0] = Some(signer(0x61, 6));
    });
}

#[test]
fn cut_during_signer_number() {
    old_or_new(&lived_in(), RecordKey::Signers, |node| {
        node.core.tables().signers.rows[0] = Some(signer(0x61, 6));
    });
}

#[test]
fn cut_during_password_save() {
    old_or_new(&lived_in(), RecordKey::Access, |node| {
        node.set(SettingOf::AdminPassword(IdentitySlot::Endpoint, "new one"));
    });
}

#[test]
fn cut_during_client_row_reuse() {
    for next in [Some(client(0x43, 1)), None] {
        old_or_new(&lived_in(), RecordKey::Client(ClientRow(0)), |node| {
            node.put_client(0, next.clone());
        });
    }
}

#[test]
fn cut_during_region_default() {
    old_or_new(&lived_in(), RecordKey::Regions, |node| {
        node.core.tables().region_meta.default = Some(RegionId(2));
    });
}

/// Whoever was told a timestamp below the new mark must not see it again.
#[test]
fn cut_during_clock_block() {
    let before = lived_in();
    let old = restart(&mut before.clone(), |node| node.boot.clock_mark.time);
    let new = EpochSecs(old.0 + 1200);
    let run = |flash: &mut MockFlash| {
        start(flash, &Start::default(), |node| {
            node.boot.clock_mark.time = new;
            if node.save(RecordKey::ClockMark).is_ok() {
                // Saved, so it is used.
                assert!(node.flash.borrow().has_power() || node.saver.fault().is_some());
            }
        });
    };
    cut_everywhere(&before, &Start::default(), run, |node| {
        assert!(node.report.lost.is_empty());
        let time = node.boot.clock_mark.time;
        let allowed = [old, new].map(|mark| [mark.0, mark.0 + 600, mark.0 + 1200]);
        assert!(allowed.as_flattened().contains(&time.0), "{time:?}");
    });
}

/// From the core, with another key, while clients have secrets made with the old one.
#[test]
fn cut_during_new_identity() {
    let private = std::array::from_fn(|i| if i < 32 { 0x50 } else { 0x61 });
    let new = IdentityKeys::from_private(&private).unwrap();
    let secret = |byte| Some(amigo_proto::SharedSecret([byte; 32]));
    let mut before = lived_in();
    let old = restart(&mut before, |node| {
        let mut one = client(0x41, 3);
        one.secret = secret(1);
        node.put_client(0, Some(one));
        node.save(RecordKey::Client(ClientRow(0))).unwrap();
        node.boot.keys[0].clone().unwrap()
    });
    let run = |flash: &mut MockFlash| {
        start(flash, &Start::default(), |node| {
            node.boot.keys[0] = Some(new.clone());
            if node.save(ENDPOINT).is_ok() {
                let mut one = client(0x41, 3);
                one.secret = secret(2);
                node.put_client(0, Some(one));
                let _ = node.save(RecordKey::Client(ClientRow(0)));
            }
        });
    };
    cut_everywhere(&before, &Start::default(), run, |node| {
        assert!(!node.report.safe_mode && node.report.lost.is_empty());
        let keys = node.boot.keys[0].clone().unwrap();
        let client = node.state().clients[0].clone().unwrap();
        let fits = if keys == old {
            secret(1)
        } else {
            assert_eq!(keys, new);
            secret(2)
        };
        assert!(client.secret.is_none() || client.secret == fits);
        assert_eq!(client.permissions, Permissions(3));
    });
}

#[test]
fn cut_during_first_start() {
    let run = |flash: &mut MockFlash| start(flash, &Start::default(), |_| {});
    cut_long(&blank_chip(), &Start::default(), run, |node| {
        assert!(!node.report.safe_mode);
        assert!(node.boot.keys[0].is_some() || !node.flash.borrow().has_power());
        let login = node.boot.settings.access.stock_admin;
        let lost = node
            .report
            .lost
            .iter()
            .any(|(key, _)| *key == RecordKey::Access);
        // Off only from the start that did not find it.
        assert!(!lost || !login);
        assert!(node.boot.clock_mark.time >= BUILD_TIME);
    });
}

#[test]
fn cut_during_repair_from_the_last_known_good_settings() {
    let mut before = lived_in();
    let old = restart(&mut before, |node| {
        let now = node.time.now_for_test();
        for key in [RecordKey::Settings, RecordKey::Regions, RecordKey::Channels] {
            node.saver.request_last_known_good(now, key).unwrap();
        }
        node.flush();
        node.state()
    });
    before.blank(CORE_A);
    before.blank(CORE_B);
    let run = |flash: &mut MockFlash| start(flash, &Start::default(), |_| {});
    cut_long(&before, &Start::default(), run, |node| {
        assert!(!node.report.safe_mode && !node.report.first_start);
        let state = node.state();
        assert_eq!(state.settings, old.settings);
        assert_eq!(state.regions, old.regions);
        assert_eq!(state.channels, old.channels);
        assert!(state.clients.iter().all(Option::is_none));
        assert!(node.boot.keys[0].is_some());
    });
}

#[test]
fn cut_during_copy_to_the_last_known_good_settings() {
    let before = lived_in();
    let old = restart(&mut before.clone(), |node| node.state());
    let run = |flash: &mut MockFlash| {
        start(flash, &Start::default(), |node| {
            let now = node.time.now_for_test();
            let key = RecordKey::Settings;
            node.saver.request_last_known_good(now, key).unwrap();
            let _ = node.flush();
        });
    };
    cut_everywhere(&before, &Start::default(), run, |node| {
        assert!(node.report.lost.is_empty());
        assert_eq!(node.state(), old);
    });
}

fn cut_during_reset(form: ResetForm) {
    let before = lived_in();
    let old = restart(&mut before.clone(), |node| node.state());
    let run = |flash: &mut MockFlash| {
        start(flash, &Start::default(), |node| {
            let _ = node.reset(form);
        });
        if flash.has_power() {
            start(flash, &Start::default(), |_| {});
        }
    };
    cut_long(&before, &Start::default(), run, |node| {
        assert!(!node.report.safe_mode && node.report.lost.is_empty());
        assert!(node.report.repaired == [0, 0]);
        let state = node.state();
        if state == old {
            // It had not begun.
            return;
        }
        assert!(state.clients.iter().all(Option::is_none));
        assert!(state.contacts.iter().all(Option::is_none));
        assert_eq!(state.settings, Settings::new(Rules::new(&CONFIG, true)));
        assert!(state.keys[0].is_some());
        match form {
            ResetForm::KeepIdentities => {
                assert_eq!(state.keys, old.keys);
                assert!(state.clock.time >= old.clock.time);
                assert!(state.signers.floor >= old.clock.time.0);
            }
            ResetForm::Everything => assert_ne!(state.keys, old.keys),
        }
    });
}

#[test]
fn cut_during_factory_reset_that_keeps_identities() {
    cut_during_reset(ResetForm::KeepIdentities);
}

#[test]
fn cut_during_factory_reset_of_everything() {
    cut_during_reset(ResetForm::Everything);
}

/// A name that was never saved must not look as if it were.
#[test]
fn cut_between_a_contact_and_its_name() {
    let before = lived_in();
    let digest = MetaDigest([1, 2, 3]);
    let run = |flash: &mut MockFlash| {
        start(flash, &Start::default(), |node| {
            let mut next = contact(0x32, 200);
            next.meta = digest;
            node.put_contact(0, Some(next));
            let name = meta(0x32, "Next", None);
            let _ = node.request_name(0, &name);
            let token = node.token();
            let now = node.time.now_for_test();
            let key = RecordKey::Contact(ContactRow(0));
            let _ = node
                .saver
                .request(now, token, key, PersistClass::Lazy, None);
            let _ = node.flush();
        });
    };
    cut_everywhere(&before, &Start::default(), run, |node| {
        assert_eq!(node.report.contacts_lost, 0);
        let contact = node.state().contacts[0].clone().unwrap();
        let name = node.name(0, &contact.key);
        if contact.meta == digest {
            assert_eq!(name.unwrap().0, b"Next");
        } else if let Some((name, _)) = name {
            let expected: &[u8] = match contact.key.0[0] {
                0x31 => b"Example",
                _ => b"Next",
            };
            assert_eq!(name, expected);
        }
    });
    assert_eq!(Key::Core(RecordKey::Contact(ContactRow(0))).kind(), None);
}
