use amigo_core::event::{Action, Actions, CommandReply, Delivery, DeliveryBody};
use amigo_core::limits::{MAX_ACTIONS, MAX_TABLE_BYTES};
use amigo_core::{
    ChannelRow, ClientEntry, ClientRole, ContactEntry, ContactFlags, CoreResources, InboxRow,
    NeighbourRow, Permissions, RegionRow, ReplySlot, Row, RxRow, SeenRow, SentRow, ShortStr, Slot,
    StoredPassword, TimeSource, Trust, TxRow,
};

#[test]
fn stale_slot_returns_nothing() {
    let mut rows = [Row::EMPTY, Row::EMPTY];
    let first = Slot::new(1, 0);
    assert_eq!(first.find(&rows), None, "empty");

    rows[1].value = Some("first");
    assert_eq!(first.find(&rows), Some(&"first"));

    rows[1].value = None;
    rows[1].generation += 1;
    assert_eq!(first.find(&rows), None);

    rows[1].value = Some("second");
    assert_eq!(first.find(&rows), None, "the row is somebody else's now");
    assert_eq!(Slot::new(1, 1).find(&rows), Some(&"second"));
    assert_eq!(Slot::new(2, 0).find(&rows), None, "no such row");

    // What the core gives for such a slot.
    assert_eq!(Delivery::EMPTY.body, DeliveryBody::Text(&[]));
    assert_eq!(Delivery::EMPTY.reply, None);
    assert_eq!(CommandReply::EMPTY.text, "");
}

#[test]
fn a_frame_cannot_be_kept() {
    trybuild::TestCases::new().compile_fail("tests/compile_fail/*.rs");
}

#[test]
fn trust_is_ordered() {
    assert!(Trust::Unproven < Trust::ChannelMember);
    assert!(Trust::ChannelMember < Trust::Contact);
    assert!(Trust::Contact < Trust::Signed);
}

#[test]
fn operator_and_time_server_rank_the_same() {
    let rank = TimeSource::rank;
    assert_eq!(rank(TimeSource::Operator), rank(TimeSource::Network));
    assert!(rank(TimeSource::Unknown) < rank(TimeSource::Mesh));
    assert!(rank(TimeSource::Mesh) < rank(TimeSource::Operator));
    assert!(rank(TimeSource::Network) < rank(TimeSource::Gps));
}

/// `src/helpers/ClientACL.h:7`. The upper bits do not count.
#[test]
fn role_is_in_the_low_bits() {
    let roles = [0xFC, 0xFD, 0xFE, 0xFF].map(|bits| Permissions(bits).role());
    assert_eq!(
        roles,
        [
            ClientRole::Guest,
            ClientRole::ReadOnly,
            ClientRole::ReadWrite,
            ClientRole::Admin
        ]
    );
}

#[test]
fn contact_flags_combine() {
    let flags = ContactFlags::FAVOURITE.with(ContactFlags::ADMIN);
    assert!(flags.contains(ContactFlags::ADMIN));
    assert!(!flags.contains(ContactFlags::IN_USE));
    assert_eq!(flags.without(ContactFlags::ADMIN), ContactFlags::FAVOURITE);
}

/// The limits are constants beside [`CoreResources`], so a larger row does not compile, also for
/// the chip. This keeps them in step: a smaller row is noticed too.
#[test]
fn row_sizes() {
    let sizes = [
        size_of::<Row<ContactEntry>>(),
        size_of::<Row<ClientEntry>>(),
        size_of::<Option<SeenRow>>(),
        size_of::<Row<TxRow>>(),
        size_of::<Row<RxRow>>(),
        size_of::<Row<InboxRow>>(),
        size_of::<Option<NeighbourRow>>(),
        size_of::<Option<RegionRow>>(),
        size_of::<Option<ChannelRow>>(),
        size_of::<SentRow>(),
    ];
    assert_eq!(sizes, [152, 156, 16, 328, 304, 288, 44, 52, 67, 8]);
    let counts = [200, 32, 512, 16, 8, 4, 50, 32, 16, 64];
    let rows: usize = sizes.iter().zip(counts).map(|(size, n)| size * n).sum();
    assert_eq!(rows, 57_864);
    let total = size_of::<CoreResources>();
    assert!((rows..=MAX_TABLE_BYTES).contains(&total), "{total}");
}

#[test]
fn actions_keep_their_order() {
    let mut actions = Actions::new();
    let action = |n: u8| Action::CommandReply(ReplySlot::new(n, 0));
    for n in 0..16 {
        actions.push(action(n));
    }
    assert_eq!(actions.room(), 0);
    assert!(actions.iter().eq((0..16).map(action)));
    actions.clear();
    assert_eq!(actions.room(), MAX_ACTIONS);
    assert_eq!(actions.iter().count(), 0);
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "too many actions")]
fn too_many_actions_are_a_fault() {
    let mut actions = Actions::new();
    for _ in 0..=MAX_ACTIONS {
        actions.push(Action::CommandReply(ReplySlot::new(0, 0)));
    }
}

#[test]
fn short_texts_are_never_cut() {
    assert_eq!(ShortStr::<4>::new("abcd").unwrap().as_str(), "abcd");
    assert_eq!(ShortStr::<4>::new("abcde"), None);
    assert_eq!(ShortStr::<4>::new("abé").unwrap().as_str(), "abé");
    assert_eq!(ShortStr::<255>::new(&"x".repeat(256)), None);
}

#[test]
fn passwords_are_hidden() {
    let password = StoredPassword::new("secret").unwrap();
    assert_eq!(format!("{password:?}"), "StoredPassword(..)");
    assert_eq!(password.reveal(), "secret");
    assert_eq!(StoredPassword::new(""), None);
}
