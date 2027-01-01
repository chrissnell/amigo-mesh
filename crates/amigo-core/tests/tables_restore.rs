//! Records from storage find their way into the tables.

use amigo_core::event::{RecordValue, RegionError, StoredRegion};
use amigo_core::tables::RestoreError;
use amigo_core::{
    ChannelId, ChannelKeyLen, ChannelRow, ClientEntry, ClientRow, ContactEntry, ContactRow,
    CoreResources, EpochSecs, IdentitySlot, Permissions, RegionId, RegionMeta, ShortStr,
    SignerList, SignerRow, SignerSource, region,
};
use amigo_proto::{ChannelHash, NodeType, PublicKey, SharedSecret};

const KEY: PublicKey = PublicKey([5; 32]);

#[test]
fn every_record_reaches_its_table() {
    let mut resources = Box::new(CoreResources::<4, 4, 1, 1, 1, 1, 1, 2, 4, 1>::new());

    let contact = ContactEntry::new(KEY, NodeType::SENSOR, EpochSecs(9));
    let client = ClientEntry {
        permissions: Permissions(3),
        ..ClientEntry::new(IdentitySlot::Relay, KEY)
    };
    let channel = ChannelRow {
        secret: SharedSecret([6; 32]),
        key_len: ChannelKeyLen::Bytes32,
        hash: ChannelHash([7]),
        name: ShortStr::new("c").unwrap(),
    };
    let mut signers = SignerList {
        floor: 77,
        ..SignerList::EMPTY
    };
    signers.rows[2] = Some(SignerRow {
        key: KEY,
        source: SignerSource::Operator,
        removed: false,
        last_number: 78,
        last_signature: [1, 2, 3, 4],
    });
    let meta = RegionMeta {
        wildcard_floods: false,
        default: Some(RegionId(4)),
        ..RegionMeta::EMPTY
    };
    let stored = StoredRegion {
        id: RegionId(4),
        parent: RegionId::WILDCARD,
        name: "hills",
        allow_floods: true,
    };
    let regions = [stored];
    let replay = RecordValue::Replay {
        row: ClientRow(2),
        last_command: EpochSecs(11),
        last_request: EpochSecs(12),
    };

    assert_eq!(
        resources.restore(replay),
        Err(RestoreError::NoSuchRow),
        "before its client"
    );
    for record in [
        RecordValue::Contact(ContactRow(1), &contact),
        RecordValue::Client(ClientRow(2), &client),
        replay,
        RecordValue::Channel(ChannelId(3), &channel),
        RecordValue::Signers(&signers),
        RecordValue::Regions {
            meta,
            rows: &regions,
        },
    ] {
        assert_eq!(resources.restore(record), Ok(()), "{record:?}");
    }

    let tables = resources.tables();
    assert_eq!(tables.contacts.values()[1], Some(contact.clone()));
    let client = ClientEntry {
        last_command: EpochSecs(11),
        last_request: EpochSecs(12),
        ..client
    };
    assert_eq!(tables.clients.values()[2], Some(client.clone()));
    assert_eq!(tables.channels[3], Some(channel.clone()));
    assert_eq!(*tables.signers, signers);
    let row = tables.regions[0].as_ref().unwrap();
    assert_eq!((row.id, row.name.as_str()), (RegionId(4), "hills"));
    assert_eq!(row.key, region::key("hills"));
    assert_eq!(tables.region_meta.default, Some(RegionId(4)));
    assert!(!tables.region_meta.wildcard_floods);

    // What does not fit is an error, and changes nothing.
    for record in [
        RecordValue::Contact(ContactRow(4), &contact),
        RecordValue::Client(ClientRow(4), &client),
        RecordValue::Channel(ChannelId(4), &channel),
    ] {
        assert_eq!(resources.restore(record), Err(RestoreError::NoSuchRow));
    }
    let same_name = RecordValue::Regions {
        meta: RegionMeta::EMPTY,
        rows: &[
            stored,
            StoredRegion {
                id: RegionId(5),
                ..stored
            },
        ],
    };
    assert_eq!(
        resources.restore(same_name),
        Err(RestoreError::Region(RegionError::BadName))
    );
    let tables = resources.tables();
    assert_eq!(tables.regions.iter().flatten().count(), 1);
    assert_eq!(tables.region_meta.default, Some(RegionId(4)));
}
