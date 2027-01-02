//! Events and settings survive being saved and loaded by a host.
#![cfg(feature = "record")]

use amigo_core::config::{BoardLimits, Profile};
use amigo_core::event::owned::OwnedEvent;
use amigo_core::event::{
    Action, BoardState, Body, Category, ChangeError, ChannelEdit, Destination, Edit, EditDone,
    Fate, Location, Note, Outcome, PersistClass, PersistError, PowerState, Question, Reading,
    ReadingKind, RecordKey, Repeated, ReplyRequest, RevertReason, RouteChoice, SendOptions,
    SendRequest, TelemetryUpdate, Through,
};
use amigo_core::settings::{Applied, Rules, SettingKey, SettingOf, SettingsError};
use amigo_core::{
    ChannelId, ChannelKeyLen, ClientRow, ContactRow, DropReason, EditToken, EpochSecs, Event,
    IdentitySlot, Link, LocalOrigin, Origin, PersistOwner, PersistToken, Port, QuestionId,
    RegionChoice, RegionId, ReplyHandle, SendToken, Settings, SettingsChange, Slot, TimeSource,
    TrialKind, TxToken,
};
use amigo_proto::{
    ChannelHash, PacketHash, PathRef, Position, PublicKey, SharedSecret, TraceHashSize,
};
use amigo_radio::{Db, Dbm, Duration, Hertz, RadioState};

const ADMIN: Origin = Origin::StockAdmin {
    client: Slot::new(1, 2),
    identity: IdentitySlot::Relay,
};

fn bodies() -> [Body<'static>; 11] {
    let port = Port(300);
    let bytes: &[u8] = &[0, 1, 0xFF];
    [
        Body::Text(bytes),
        Body::Command(b"ver"),
        Body::Port {
            port,
            bytes,
            want_reply: true,
        },
        Body::Signed {
            port,
            bytes,
            want_reply: true,
        },
        Body::Signed {
            port,
            bytes,
            want_reply: false,
        },
        Body::ChannelData {
            data_type: 0xFF00,
            port: Some(port),
            bytes,
        },
        Body::Request { kind: 3, bytes },
        Body::Login { password: b"x" },
        Body::Advert,
        Body::Discover { types: 4 },
        Body::Trace {
            route: bytes,
            hash_size: TraceHashSize::Four,
        },
    ]
}

fn telemetry() -> [TelemetryUpdate<'static>; 4] {
    [
        TelemetryUpdate::Set {
            channel: 2,
            reading: Reading::Distance(0.412),
            category: Category::Environment,
            max_age: Some(Duration::from_secs(60)),
        },
        TelemetryUpdate::Clear {
            channel: 2,
            kind: ReadingKind::Distance,
        },
        TelemetryUpdate::Location(Some(Location {
            position: Position {
                latitude: -1,
                longitude: 2,
            },
            altitude: 3.5,
        })),
        TelemetryUpdate::SensorSetting {
            name: "level",
            value: "high",
        },
    ]
}

/// Compares through `with`, so the way back to a borrowed event is covered as well.
fn round_trip(event: Event<'_>) {
    let owned = OwnedEvent::from(event);
    let json = serde_json::to_string(&owned).unwrap();
    let loaded: OwnedEvent = serde_json::from_str(&json).unwrap();
    assert_eq!(loaded, owned);
    loaded.with(|loaded| assert_eq!(loaded, event, "{json}"));
}

#[test]
fn event_serde_round_trip() {
    let link = Link::LORA;
    let airtime = Duration::from_micros(713_728);
    let request = SendRequest {
        token: SendToken(7),
        from: IdentitySlot::Endpoint,
        to: Destination::Contact(PublicKey([9; 32])),
        body: Body::Advert,
        options: SendOptions::default(),
    };
    for body in bodies() {
        round_trip(Event::Send(SendRequest { body, ..request }));
    }
    let hops = [1, 2, 3, 4];
    for (region, route) in [
        (RegionChoice::Default, RouteChoice::Auto),
        (RegionChoice::None, RouteChoice::Flood),
        (RegionChoice::Named(RegionId(3)), RouteChoice::ZeroHop),
        (
            RegionChoice::Default,
            RouteChoice::Direct(PathRef::parse(0x42, &hops).unwrap()),
        ),
    ] {
        let options = SendOptions {
            region,
            route,
            deadline: Some(airtime),
            hold: true,
            ..SendOptions::default()
        };
        round_trip(Event::Send(SendRequest { options, ..request }));
    }
    let options = SendOptions {
        attempts: 2,
        confirm: false,
        ..SendOptions::default()
    };
    round_trip(Event::Send(SendRequest { options, ..request }));
    for update in telemetry() {
        round_trip(Event::Telemetry(update));
    }
    let token = PersistToken {
        owner: PersistOwner::Signer,
        number: 1,
    };
    for event in [
        Event::Received {
            link,
            bytes: &[1, 2, 3],
            snr: Db(-13),
            rssi: Dbm(-401),
            airtime,
        },
        Event::Damaged { link, airtime },
        Event::TxDone(TxToken(1)),
        Event::TxFailed(TxToken(2)),
        Event::ChannelBusy(TxToken(3)),
        Event::Cancel(SendToken(4)),
        Event::Reply(ReplyRequest {
            to: ReplyHandle {
                row: Slot::new(3, 500),
                identity: IdentitySlot::Relay,
                limit: 161,
            },
            bytes: b"yes",
        }),
        Event::Command {
            from: LocalOrigin::Usb,
            line: "set name \"é\"",
        },
        Event::CommandMore(LocalOrigin::Usb),
        Event::CommandMore(LocalOrigin::Application),
        Event::TextListeners(true),
        Event::TextListeners(false),
        Event::PortRoom {
            port: Port(16),
            room: Some(2),
            signed_only: true,
        },
        Event::PortRoom {
            port: Port(17),
            room: None,
            signed_only: false,
        },
        Event::Board(BoardState::default()),
        Event::Board(BoardState {
            battery_millivolts: Some(4200),
            chip_temperature: Some(41.5),
            usb: Some(true),
            solar_charging: Some(false),
            external_power: true,
            charging: true,
            radio_faults: 3,
            radio_resets: 2,
            storage_fault: true,
        }),
        Event::Edit {
            token: EditToken(5),
            edit: Edit::Settings(SettingsChange(&[
                SettingOf::Name(IdentitySlot::Relay, "a \"hill\""),
                SettingOf::AirtimeFactor(0.1),
                SettingOf::Latitude(47.606_209),
            ])),
        },
        Event::Edit {
            token: EditToken(6),
            edit: Edit::Channel(ChannelEdit::Set {
                row: Some(ChannelId(15)),
                name: "#hills",
                secret: &SharedSecret([0xCD; 32]),
                key_len: ChannelKeyLen::Bytes16,
            }),
        },
        Event::Edit {
            token: EditToken(7),
            edit: Edit::Channel(ChannelEdit::Remove(ChannelId(1))),
        },
        Event::Answer {
            question: QuestionId(8),
            text: Ok("no crash"),
        },
        Event::Answer {
            question: QuestionId(9),
            text: Err(()),
        },
        Event::TimeSet {
            time: EpochSecs(1_800_000_000),
            source: TimeSource::Gps,
        },
        Event::Persisted {
            token,
            result: Ok(()),
        },
        Event::Persisted {
            token,
            result: Err(PersistError::Full),
        },
        Event::RadioState(RadioState::Recovering),
        Event::Power(PowerState::Woke {
            slept: Some(airtime),
        }),
        Event::Power(PowerState::PrepareSleep {
            wake_after: airtime,
        }),
        Event::ImageConfirmed,
        Event::Tick,
    ] {
        round_trip(event);
    }
}

fn notes() -> Vec<Note> {
    let packet = |snr, rssi, fate| Note::Packet {
        hash: PacketHash([1, 2, 3, 4, 5, 6, 7, 8]),
        header: 0x11,
        hops: 3,
        snr,
        rssi,
        airtime: Duration::from_micros(713_728),
        fate,
    };
    let (snr, rssi) = (Some(Db(-13)), Some(Dbm(-401)));
    let mut notes = vec![
        packet(snr, rssi, Fate::Heard),
        packet(snr, rssi, Fate::Relayed),
        packet(None, None, Fate::Sent),
        Note::Damaged {
            airtime: Duration::from_micros(1),
        },
        Note::Waited {
            hash: PacketHash([8; 8]),
            waited: Duration::from_millis(412),
        },
        Note::SignersLost,
        Note::ContactsFull,
        Note::ClientsFull,
        Note::TelemetryFull,
        Note::SensorSettingsFull,
        Note::KeysClash,
        Note::SaveFailed(RecordKey::Contact(ContactRow(199))),
    ];
    notes.extend(
        DropReason::ALL
            .iter()
            .map(|reason| packet(snr, rssi, Fate::Dropped(*reason))),
    );
    let hash = PacketHash([8; 8]);
    notes.extend([true, false].map(|good| Note::Signature { hash, good }));
    notes.extend(
        [
            Repeated::Own,
            Repeated::Direct,
            Repeated::Flood(Through::Us),
            Repeated::Flood(Through::Others),
            Repeated::Flood(Through::Unknown),
        ]
        .map(|of| Note::Repeat { hash, of }),
    );
    for kind in [TrialKind::Radio, TrialKind::Power, TrialKind::DefaultRegion] {
        notes.extend([Note::TrialBegan(kind), Note::TrialKept(kind)]);
        for why in [
            RevertReason::TimeOut,
            RevertReason::Restart,
            RevertReason::Command,
        ] {
            notes.push(Note::TrialReverted { kind, why });
        }
    }
    notes
}

fn questions() -> [Question; 5] {
    [
        Question::Crash,
        Question::ClearCrash,
        Question::Events,
        Question::SetSensor(Slot::new(2, 9)),
        Question::FactoryReset,
    ]
}

/// Each way an edit can end.
fn results() -> [Result<EditDone, ChangeError>; 15] {
    [
        Ok(EditDone::Settings(Applied::Now)),
        Ok(EditDone::Settings(Applied::AfterReboot)),
        Ok(EditDone::Settings(Applied::Trial)),
        Ok(EditDone::Channel(ChannelId(15))),
        Err(ChangeError::Busy),
        Err(ChangeError::Settings(SettingsError::TwoRecords)),
        Err(ChangeError::Save(PersistError::Flash)),
        Err(ChangeError::ChannelsFull),
        Err(ChangeError::UnknownChannel),
        Err(ChangeError::BadChannelName),
        Err(ChangeError::UnknownRegion),
        Err(ChangeError::KeyClash(IdentitySlot::Endpoint)),
        Err(ChangeError::NoTrial),
        Err(ChangeError::NoRandom),
        Err(ChangeError::Settings(SettingsError::OutOfRange(
            SettingKey::TextAttempts,
        ))),
    ]
}

#[test]
fn notes_questions_and_results_round_trip() {
    let mut actions: Vec<_> = notes().into_iter().map(Action::Note).collect();
    actions.extend(questions().map(|about| Action::Ask {
        question: QuestionId(3),
        about,
    }));
    actions.extend(results().map(|result| Action::Edited {
        token: EditToken(4),
        result,
    }));
    let json = serde_json::to_string(&actions).unwrap();
    assert_eq!(serde_json::from_str::<Vec<Action>>(&json).unwrap(), actions);
}

#[test]
fn actions_and_settings_round_trip() {
    let actions = [
        Action::Deliver(Slot::new(255, 65_535)),
        Action::Persist {
            token: PersistToken {
                owner: PersistOwner::Server,
                number: 9,
            },
            key: RecordKey::Client(ClientRow(31)),
            class: PersistClass::Critical,
        },
        Action::Outcome {
            token: SendToken(1),
            outcome: Outcome::Replied(Slot::new(1, 1)),
        },
    ];
    let json = serde_json::to_string(&actions).unwrap();
    assert_eq!(serde_json::from_str::<[Action; 3]>(&json).unwrap(), actions);

    let mut settings = Settings::new(Rules {
        profile: Profile::Repeater,
        relay_allowed: true,
        sleeps: false,
        board: BoardLimits {
            min_frequency: Hertz(150_000_000),
            max_frequency: Hertz(960_000_000),
            min_power: Dbm(0),
            max_power: Dbm(100),
            default_power: Dbm(88),
            fem_rx_gain: true,
            fem_tx_gain: false,
            adc_multiplier: false,
        },
        image_confirmed: false,
    });
    for change in [
        SettingOf::Name(IdentitySlot::Relay, "hill"),
        SettingOf::AdminPassword(IdentitySlot::Relay, "secret"),
        SettingOf::TxPower(Dbm(40)),
    ] {
        settings.apply(SettingsChange(&[change]), ADMIN).unwrap();
    }
    let json = serde_json::to_string(&settings).unwrap();
    assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), settings);
}

/// Hosts keep keys as text, so a recording can be read by eye.
#[test]
fn keys_are_hex() {
    let to = Destination::Contact(PublicKey([0xAB; 32]));
    assert!(serde_json::to_string(&to).unwrap().contains("abab"));
    assert_eq!(serde_json::to_string(&ChannelHash([7])).unwrap(), "\"07\"");
}
