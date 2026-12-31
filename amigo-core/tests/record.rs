//! Events and settings survive being saved and loaded by a host.
#![cfg(feature = "record")]

use amigo_core::config::{BoardLimits, Profile};
use amigo_core::event::owned::OwnedEvent;
use amigo_core::event::{
    Action, Body, Category, Destination, Location, Outcome, PersistClass, PersistError, PowerState,
    Reading, ReadingKind, RecordKey, ReplyRequest, RouteChoice, SendOptions, SendRequest,
    TelemetryUpdate,
};
use amigo_core::settings::{Rules, SettingOf};
use amigo_core::{
    ClientRow, EpochSecs, Event, IdentitySlot, Link, Origin, PersistOwner, PersistToken, Port,
    RegionChoice, RegionId, ReplyHandle, SendToken, Settings, SettingsChange, Slot, TimeSource,
    TxToken,
};
use amigo_proto::{ChannelHash, PathRef, Position, PublicKey, TraceHashSize};
use amigo_radio::{Db, Dbm, Duration, Hertz, RadioState};

const ADMIN: Origin = Origin::StockAdmin {
    client: Slot::new(1, 2),
    identity: IdentitySlot::Relay,
};

fn bodies() -> [Body<'static>; 10] {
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
        Body::Signed { port, bytes },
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

fn telemetry() -> [TelemetryUpdate<'static>; 6] {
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
        TelemetryUpdate::Battery {
            millivolts: Some(4200),
        },
        TelemetryUpdate::ChipTemperature(Some(41.5)),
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
            from: ADMIN,
            line: "set name \"é\"",
        },
        Event::CommandMore,
        Event::PortRoom {
            port: Port(16),
            free: 2,
        },
        Event::ConfigChanged(SettingsChange(&[
            SettingOf::Name(IdentitySlot::Relay, "a \"hill\""),
            SettingOf::AirtimeFactor(0.1),
            SettingOf::Latitude(47.606_209),
        ])),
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
