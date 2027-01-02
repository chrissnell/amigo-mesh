//! Turns the lines of the log into sentences.
//!
//! A packet has several lines, one after the other, with the same hash. They become one sentence.
//! Something that the node does with it later becomes another.

use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write;

use crate::explain;
use crate::names::{Names, Place, clean};

/// Packets whose later lines are still understood.
const REMEMBERED: usize = 256;

#[derive(Clone, Default)]
struct Fields(Vec<(String, String)>);

impl Fields {
    fn parse(text: &str) -> Self {
        let fields = text.split_whitespace();
        let fields = fields.filter_map(|field| field.split_once('='));
        Self(
            fields
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        )
    }

    fn get(&self, name: &str) -> Option<&str> {
        let mut fields = self.0.iter();
        fields
            .find(|(other, _)| other == name)
            .map(|(_, value)| value.as_str())
    }

    fn number(&self, name: &str) -> u64 {
        self.get(name)
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }

    fn list(&self) -> String {
        let fields = self.0.iter().filter(|(name, _)| name != "event");
        let fields: Vec<_> = fields
            .map(|(name, value)| format!("{} {value}", name.replace('_', " ")))
            .collect();
        fields.join(", ")
    }
}

/// The lines of one packet that came together.
struct Group {
    at: u64,
    hash: String,
    /// `heard`, `relayed`, `dropped` or `sent`.
    fate: Option<(String, Fields)>,
    path: Option<Fields>,
    /// What only some types have: `advert`, `address`, `channel`, `trace`, `search` or `found`.
    more: Option<(String, Fields)>,
    waited: Option<u64>,
    repeat: Option<Fields>,
    signature: Option<bool>,
}

struct Seen {
    hash: String,
    what: String,
    is_relayed: bool,
    /// Waits for the check of its signature. Before that, anybody could have made it.
    advert: Option<Fields>,
}

#[derive(Default)]
pub struct View {
    pub names: Names,
    /// Explains everything when it comes for the first time.
    pub explains: bool,
    explained: BTreeSet<String>,
    group: Option<Group>,
    seen: VecDeque<Seen>,
    knows_format: bool,
}

/// What to print, and the uptime of the node in milliseconds if the line has one.
pub type Shown = (Option<u64>, String);

fn is_fate(event: &str) -> bool {
    matches!(event, "heard" | "relayed" | "dropped" | "sent")
}

impl View {
    pub fn line(&mut self, line: &str, out: &mut Vec<Shown>) {
        let line = &clean(line);
        let Some(record) = line.strip_prefix('@') else {
            self.text(line, out);
            return;
        };
        let mut parts = record.splitn(3, ' ');
        let (format, at, fields) = (parts.next(), parts.next(), parts.next());
        let (Some(format), Some(Ok(at)), Some(fields)) = (format, at.map(str::parse), fields)
        else {
            return;
        };
        if format != "1" {
            if !self.knows_format {
                let text =
                    format!("This log has the format {format}, and this program knows only 1.");
                out.push((None, text));
                self.knows_format = true;
            }
            return;
        }
        let fields = Fields::parse(fields);
        let Some(event) = fields.get("event").map(str::to_owned) else {
            return;
        };
        match fields.get("hash").map(str::to_owned) {
            Some(hash) => self.packet(at, &event, hash, fields, out),
            None => {
                self.flush(out);
                out.push((Some(at), self.other(&event, &fields)));
            }
        }
    }

    /// Lines for people. Those of the console itself are left out.
    fn text(&mut self, line: &str, out: &mut Vec<Shown>) {
        if let Some((_, key)) = line.split_once(" ID: ") {
            self.names.learn(key, Some("this node"), None);
        } else if line.starts_with('[') {
            self.flush(out);
            out.push((None, line.into()));
        }
    }

    fn packet(&mut self, at: u64, event: &str, hash: String, fields: Fields, out: &mut Vec<Shown>) {
        let is_next = self.group.as_ref().is_some_and(|group| {
            group.hash != hash
                || (is_fate(event) && group.fate.is_some())
                || (event == "path" && group.path.is_some())
        });
        if is_next {
            self.flush(out);
        }
        let group = self.group.get_or_insert(Group {
            at,
            hash,
            fate: None,
            path: None,
            more: None,
            waited: None,
            repeat: None,
            signature: None,
        });
        match event {
            _ if is_fate(event) => group.fate = Some((event.into(), fields)),
            "path" => group.path = Some(fields),
            "waited" => group.waited = Some(fields.number("waited_ms")),
            "repeat" => group.repeat = Some(fields),
            "signature" => group.signature = Some(fields.get("good") == Some("yes")),
            _ => group.more = Some((event.into(), fields)),
        }
    }

    /// The packet whose lines came last is complete.
    pub fn flush(&mut self, out: &mut Vec<Shown>) {
        let Some(group) = self.group.take() else {
            return;
        };
        let before = self.seen.iter().position(|seen| seen.hash == group.hash);
        let before = before.and_then(|at| self.seen.remove(at));
        let (fate, facts) = group.fate.clone().unwrap_or_default();

        let more = group.more.as_ref();
        let advert = more.filter(|(event, _)| event == "advert");
        let advert = advert.map(|(_, advert)| advert.clone());
        let mut advert = advert.or(before.as_ref().and_then(|seen| seen.advert.clone()));
        let is_relayed = fate == "relayed"
            || group.waited.is_some()
            || before.as_ref().is_some_and(|seen| seen.is_relayed);
        let is_own = fate == "sent" && !is_relayed;
        if (group.signature == Some(true) || is_own)
            && let Some(advert) = advert.take()
        {
            self.learn(&advert);
        }

        let known = before.as_ref().map(|seen| seen.what.clone());
        // Without the details, a packet that was seen before is described as it was then.
        let what = match (known, &group.more) {
            (Some(known), None) => known,
            _ => self.what(&group, &facts),
        };
        let is_new = before.is_none();
        let text = self.sentence(&group, &fate, &facts, &what, is_new, is_own);
        self.seen.push_front(Seen {
            hash: group.hash.clone(),
            what,
            is_relayed,
            advert,
        });
        self.seen.truncate(REMEMBERED);
        if let Some(text) = text {
            let tag = group.hash.get(..4).unwrap_or_default();
            out.push((Some(group.at), format!("#{tag} {text}")));
            self.explain(&group, &fate, &facts, out);
        }
    }

    fn learn(&mut self, advert: &Fields) {
        let degrees = |name| advert.get(name).and_then(|value| value.parse().ok());
        let place = degrees("lat").zip(degrees("lon"));
        let place = place.and_then(|(latitude, longitude)| Place::new(latitude, longitude));
        // The log has no spaces in names.
        let name = advert.get("name").map(|name| name.replace('_', " "));
        let key = advert.get("key").unwrap_or_default();
        self.names.learn(key, name.as_deref(), place);
    }

    /// `None` for a line that only repeats what was said before.
    fn sentence(
        &self,
        group: &Group,
        fate: &str,
        facts: &Fields,
        what: &str,
        is_new: bool,
        is_own: bool,
    ) -> Option<String> {
        let reason = facts.get("reason").unwrap_or_default();
        let why = explain::drop_in_short(reason).unwrap_or(reason);
        let waited = group.waited.map(|ms| format!(" after {}", seconds(ms)));
        let waited = waited.unwrap_or_default();
        if fate == "sent" {
            return Some(match is_own {
                true => format!("We sent: {what}{}.", self.way(group, facts, true)),
                false => format!("We passed it on{waited}: {what}."),
            });
        }
        let has_path = group.path.is_some();
        if !is_new && !has_path {
            // Something had to be waited for, such as the check of a signature.
            return match fate {
                "relayed" => Some(format!("We pass it on: {what}.")),
                "dropped" => Some(format!("Dropped, because {why}: {what}.")),
                _ if group.signature == Some(false) => {
                    Some(format!("Its signature is wrong: {what}."))
                }
                _ => None,
            };
        }

        let mut text = capital(what);
        text += &self.way(group, facts, false);
        text += match group.signature {
            Some(true) => ", signed correctly",
            Some(false) => ", with a wrong signature",
            None => "",
        };
        text += ".";
        let repeat = group.repeat.as_ref();
        let of = repeat.and_then(|repeat| repeat.get("of"));
        let through = repeat.and_then(|repeat| repeat.get("through_us"));
        text += match (of, through) {
            (Some("own"), _) => " We made this packet, and another node has repeated it.",
            (Some(_), Some("yes")) => " We had passed it on, and it came back through us.",
            (Some(_), Some("no")) => " We know it already, and this copy took another way.",
            (Some(_), Some(_)) => {
                " We know it already, and it cannot be said whether this copy came through us."
            }
            (Some(_), None) => " We know it already, and the next node has passed it on.",
            _ => "",
        };
        match fate {
            "relayed" => text += " We pass it on.",
            "dropped" if of.is_none() => {
                let _ = write!(text, " Dropped, because {why}.");
            }
            "" => text += " It has to wait here first.",
            _ => {}
        }
        let _ = write!(text, "{}", heard_how_well(facts));
        Some(text)
    }

    /// What kind of packet it is, and from whom to whom as far as anybody can see.
    fn what(&self, group: &Group, facts: &Fields) -> String {
        let (event, more) = group.more.clone().unwrap_or_default();
        let show = |field: &str| more.get(field).map(|prefix| self.names.show(prefix));
        let between = match (show("from"), show("to")) {
            (Some(from), Some(to)) => format!(", from {from} to {to}"),
            _ => String::new(),
        };
        let channel = more.get("channel").map(|hash| format!(" {hash}"));
        let channel = channel.unwrap_or_default();
        match facts.get("type").unwrap_or_default() {
            "Req" => format!("request{between}"),
            "Response" => format!("answer to a request{between}"),
            "TxtMsg" => format!("text between two people{between}"),
            "Path" => format!("message about a path{between}"),
            "AnonReq" => format!("login or first request{between}"),
            "Ack" => "acknowledgement".into(),
            "GrpTxt" => format!("message in the channel{channel}"),
            "GrpData" => format!("data in the channel{channel}"),
            "Advert" if event == "advert" => advert(&more),
            "Advert" => "advert".into(),
            "Trace" if event == "trace" => {
                let size = more.number("route_size");
                let route = self.hops(more.get("route").unwrap_or_default(), size);
                let snr = more.get("snr").unwrap_or_default().replace(',', ", ");
                match snr.is_empty() {
                    true => format!("trace along {route}"),
                    false => format!("trace along {route}, heard so far with {snr} dB"),
                }
            }
            "Trace" => "trace".into(),
            "Multipart" => "part of a set of packets".into(),
            "Control" if event == "search" => "search for the nodes nearby".into(),
            "Control" if event == "found" => {
                let (key, kind) = (show("key"), more.get("type"));
                format!(
                    "answer to a search for nodes, from {} ({})",
                    key.unwrap_or_default(),
                    kind.unwrap_or("unknown")
                )
            }
            "Control" => "control packet".into(),
            "RawCustom" => "data of an application".into(),
            _ => "packet".into(),
        }
    }

    /// Where it has been, or where it has to go.
    fn way(&self, group: &Group, facts: &Fields, is_ours: bool) -> String {
        let mut text = String::new();
        let path = group.path.as_ref();
        if let Some(codes) = path.and_then(|path| path.get("region")) {
            let code = codes.split(',').next().unwrap_or_default();
            let _ = write!(text, ", in a region (code {code})");
        }
        let count = facts.number("hops");
        let list = path.and_then(|path| {
            let hops = path.get("path").filter(|hops| !hops.is_empty())?;
            Some(format!(": {}", self.hops(hops, path.number("path_size"))))
        });
        let list = list.unwrap_or_default();
        let plural = if count == 1 { "" } else { "s" };
        // The path of a trace is part of its description.
        text += &match (facts.get("route"), facts.get("type"), count) {
            (_, Some("Trace"), _) => list,
            (None, ..) => list.replacen(": ", ", with the path ", 1),
            (Some("flood"), _, _) if is_ours => String::new(),
            (Some("flood"), _, 0) => ", directly from its sender".into(),
            (Some("flood"), _, _) => format!(", came through {count} repeater{plural}{list}"),
            (_, _, 0) => ", with nobody in between".into(),
            _ => format!(", still to go through {count} repeater{plural}{list}"),
        };
        text
    }

    fn hops(&self, hops: &str, size: u64) -> String {
        let (hops, end) = match hops.strip_suffix("..") {
            Some(hops) => (hops, " > ..."),
            None => (hops, ""),
        };
        let digits = usize::try_from(size).unwrap_or(1).clamp(1, 8) * 2;
        let hops = hops.as_bytes().chunks(digits);
        let hops: Vec<_> = hops
            .map(|hop| self.names.show(&String::from_utf8_lossy(hop)))
            .collect();
        hops.join(" > ") + end
    }

    fn other(&mut self, event: &str, fields: &Fields) -> String {
        match event {
            "damaged" => "A packet arrived damaged.".into(),
            "start" => {
                self.seen.clear();
                let version = fields.get("version").unwrap_or("unknown");
                format!("The node has started, version {version}.")
            }
            "summary" => summary(fields),
            "drops" => {
                let drops = fields.0.iter().filter(|(name, _)| name != "event");
                let drops: Vec<_> = drops
                    .map(|(reason, count)| {
                        let why = explain::drop_in_short(reason).unwrap_or(reason);
                        format!("{count} because {why}")
                    })
                    .collect();
                format!("Of those, dropped: {}.", drops.join(", "))
            }
            _ => format!("{}: {}.", capital(event), fields.list()),
        }
    }

    fn explain(&mut self, group: &Group, fate: &str, facts: &Fields, out: &mut Vec<Shown>) {
        if !self.explains {
            return;
        }
        let through = group
            .repeat
            .as_ref()
            .and_then(|repeat| repeat.get("through_us"));
        let all = [
            facts.get("type").and_then(explain::packet_type),
            facts.get("route").and_then(explain::route),
            facts.get("reason").and_then(explain::drop_reason),
            through.map(|_| explain::THROUGH_US),
            group.signature.map(|_| explain::SIGNATURE),
            (fate == "relayed").then_some(explain::RELAYED),
        ];
        for text in all.into_iter().flatten() {
            if self.explained.insert(text.into()) {
                out.push((None, format!("    {text}")));
            }
        }
    }
}

fn advert(fields: &Fields) -> String {
    let get = |name| fields.get(name).unwrap_or_default();
    let name = get("name").replace('_', " ");
    let mut text = match name.is_empty() {
        true => format!("advert of {}, without a name", get("key")),
        false => format!("advert of {name} ({})", get("key")),
    };
    if let Some(kind) = fields.get("type") {
        let _ = write!(text, ", {kind}");
    }
    if let Some((latitude, longitude)) = fields.get("lat").zip(fields.get("lon")) {
        let _ = write!(text, ", at {latitude}, {longitude}");
    }
    text
}

fn summary(fields: &Fields) -> String {
    let get = |name| fields.number(name);
    let of_time = |name| {
        let (ms, all) = (get(name), get("seconds").max(1) * 1000);
        let tenths = ms * 1000 / all;
        format!("{} ({}.{} %)", seconds(ms), tenths / 10, tenths % 10)
    };
    format!(
        "In the last {}: heard {}, and {} more were damaged. Dropped {}. Passed on {}, of which {} \
         were floods, and {} of those came back through us. Sent {} in all. Time on air: {} \
         sending, {} receiving.",
        seconds(get("seconds") * 1000),
        get("heard"),
        get("damaged"),
        get("dropped"),
        get("relayed"),
        get("relayed_floods"),
        get("came_back"),
        get("sent"),
        of_time("tx_ms"),
        of_time("rx_ms"),
    )
}

fn heard_how_well(facts: &Fields) -> String {
    match (facts.get("snr"), facts.get("rssi")) {
        (Some(snr), Some(rssi)) => format!(" [{rssi} dBm, SNR {snr} dB]"),
        _ => String::new(),
    }
}

fn seconds(ms: u64) -> String {
    match ms {
        60_000.. if ms % 60_000 == 0 => format!("{} min", ms / 60_000),
        _ => format!("{}.{} s", ms / 1000, ms % 1000 / 100),
    }
}

fn capital(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().map(|first| first.to_ascii_uppercase());
    first.into_iter().chain(chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(view: &mut View, log: &str) -> Vec<String> {
        let mut out = Vec::new();
        log.lines().for_each(|line| view.line(line, &mut out));
        view.flush(&mut out);
        out.into_iter().map(|(_, text)| text).collect()
    }

    const ADVERTS: &str = "\
Repeater ID: 5F00000000000000000000000000000000000000000000000000000000000000
@1 1000 event=heard hash=AAAA000000000001 type=Advert route=flood hops=0 snr=8.00 rssi=-80.00 airtime_ms=700
@1 1000 event=path hash=AAAA000000000001 way=received payload=112 path_size=1 path=
@1 1000 event=advert hash=AAAA000000000001 key=A10000000001 time=1800000000 type=repeater lat=12.500000 lon=-0.250000 name=Hill_Top
@1 1030 event=signature hash=AAAA000000000001 good=yes
@1 1030 event=relayed hash=AAAA000000000001 type=Advert route=flood hops=0 snr=8.00 rssi=-80.00 airtime_ms=700
@1 2000 event=heard hash=AAAA000000000002 type=Advert route=flood hops=1 snr=8.00 rssi=-80.00 airtime_ms=700
@1 2000 event=path hash=AAAA000000000002 way=received payload=112 path_size=1 path=A1
@1 2000 event=advert hash=AAAA000000000002 key=B20000000002 time=1800000000 type=chat name=Liar
@1 2030 event=signature hash=AAAA000000000002 good=no
@1 2030 event=dropped hash=AAAA000000000002 type=Advert route=flood hops=1 snr=8.00 rssi=-80.00 airtime_ms=700 reason=BadSignature
";

    #[test]
    fn names_come_from_adverts_that_are_signed_correctly() {
        let view = &mut View::default();
        assert_eq!(
            read(view, ADVERTS),
            [
                "#AAAA Advert of Hill Top (A10000000001), repeater, at 12.500000, -0.250000, \
                 directly from its sender, signed correctly. [-80.00 dBm, SNR 8.00 dB]",
                "#AAAA We pass it on: advert of Hill Top (A10000000001), repeater, at 12.500000, \
                 -0.250000.",
                "#AAAA Advert of Liar (B20000000002), chat, came through 1 repeater: A1 (Hill \
                 Top?), with a wrong signature. [-80.00 dBm, SNR 8.00 dB]",
                "#AAAA Dropped, because its signature is wrong: advert of Liar (B20000000002), \
                 chat.",
            ]
        );
        assert_eq!(view.names.show("A1"), "A1 (Hill Top?)");
        assert_eq!(view.names.show("B2"), "B2");
        assert_eq!(view.names.show("5F"), "5F (this node?)");
    }

    #[test]
    fn a_text_that_is_relayed_and_comes_back() {
        let view = &mut View::default();
        view.names.learn("A10000000001", Some("Hill"), None);
        view.names.learn("A10000000002", Some("Lake"), None);
        view.names.learn("B20000000003", Some("Pier"), None);
        let log = "\
@1 5000 event=relayed hash=24AF000000000001 type=TxtMsg route=flood hops=4 snr=5.00 rssi=-100.00 airtime_ms=304
@1 5001 event=path hash=24AF000000000001 way=received payload=36 path_size=1 path=A1B2C3D4
@1 5002 event=address hash=24AF000000000001 to=B2 from=E5
@1 5412 event=path hash=24AF000000000001 way=sent payload=36 path_size=1 path=A1B2C3D45F
@1 5412 event=address hash=24AF000000000001 to=B2 from=E5
@1 5412 event=sent hash=24AF000000000001 type=TxtMsg route=flood hops=5 airtime_ms=324
@1 5412 event=waited hash=24AF000000000001 waited_ms=412
@1 6000 event=dropped hash=24AF000000000001 type=TxtMsg route=flood hops=6 snr=5.00 rssi=-100.00 airtime_ms=304 reason=DuplicateFlood
@1 6000 event=repeat hash=24AF000000000001 of=relayed through_us=yes
@1 6000 event=path hash=24AF000000000001 way=received payload=36 path_size=1 path=A1B2C3D45FF6
@1 6000 event=address hash=24AF000000000001 to=B2 from=E5
@1 7000 event=dropped hash=24AF000000000001 type=TxtMsg route=flood hops=1 snr=5.00 rssi=-100.00 airtime_ms=304 reason=DuplicateFlood
@1 7000 event=repeat hash=24AF000000000001 of=relayed through_us=no
@1 7000 event=path hash=24AF000000000001 way=received payload=36 path_size=1 path=F6
@1 7000 event=address hash=24AF000000000001 to=B2 from=E5
";
        assert_eq!(
            read(view, log),
            [
                "#24AF Text between two people, from E5 to B2 (Pier?), came through 4 repeaters: \
                 A1 (one of 2: Hill, Lake) > B2 (Pier?) > C3 > D4. We pass it on. [-100.00 dBm, \
                 SNR 5.00 dB]",
                "#24AF We passed it on after 0.4 s: text between two people, from E5 to B2 \
                 (Pier?).",
                "#24AF Text between two people, from E5 to B2 (Pier?), came through 6 repeaters: \
                 A1 (one of 2: Hill, Lake) > B2 (Pier?) > C3 > D4 > 5F > F6. We had passed it on, \
                 and it came back through us. [-100.00 dBm, SNR 5.00 dB]",
                "#24AF Text between two people, from E5 to B2 (Pier?), came through 1 repeater: \
                 F6. We know it already, and this copy took another way. [-100.00 dBm, SNR 5.00 \
                 dB]",
            ]
        );
    }

    #[test]
    fn other_packets() {
        let view = &mut View::default();
        let log = "\
@1 1 event=dropped hash=0001000000000000 type=GrpTxt route=direct hops=2 snr=5.00 rssi=-100.00 airtime_ms=3 reason=NotForUs
@1 1 event=path hash=0001000000000000 way=received payload=20 region=ABCD,0000 path_size=2 path=A1B2C3D4
@1 1 event=channel hash=0001000000000000 channel=4B
@1 2 event=relayed hash=0002000000000000 type=Trace route=direct hops=1 airtime_ms=3
@1 2 event=path hash=0002000000000000 way=received payload=12
@1 2 event=trace hash=0002000000000000 route_size=1 route=A1B2.. snr=-3.25,7.00
@1 3 event=path hash=0003000000000000 way=sent payload=20 path_size=1 path=
@1 3 event=sent hash=0003000000000000 type=Ack route=flood hops=0 airtime_ms=3
@1 3 event=path hash=0003000000000000 way=sent payload=20 path_size=1 path=
@1 3 event=sent hash=0003000000000000 type=Ack route=flood hops=0 airtime_ms=3
@1 4 event=dropped hash=0003000000000000 type=Ack route=flood hops=1 airtime_ms=3 reason=DuplicateFlood
@1 4 event=repeat hash=0003000000000000 of=own
@1 4 event=path hash=0003000000000000 way=received payload=20 path_size=1 path=A1
@1 5 event=path hash=0004000000000000 way=received payload=20 path_size=1 path=A1
@1 5 event=damaged airtime_ms=3
@1 6 event=dropped hash=0004000000000000 type=GrpData route=flood hops=1 airtime_ms=3 reason=HopLimit
";
        assert_eq!(
            read(view, log),
            [
                "#0001 Message in the channel 4B, in a region (code ABCD), still to go through 2 \
                 repeaters: A1B2 > C3D4. Dropped, because it was for another node. [-100.00 dBm, \
                 SNR 5.00 dB]",
                "#0002 Trace along A1 > B2 > ..., heard so far with -3.25, 7.00 dB. We pass it on.",
                "#0003 We sent: acknowledgement.",
                "#0003 We sent: acknowledgement.",
                "#0003 Acknowledgement, came through 1 repeater: A1. We made this packet, and \
                 another node has repeated it.",
                "#0004 Packet, with the path A1. It has to wait here first.",
                "A packet arrived damaged.",
                "#0004 Dropped, because it had come too far: packet.",
            ]
        );
    }

    #[test]
    fn lines_without_details() {
        let view = &mut View::default();
        let log = "\
@1 1 event=heard hash=0001000000000000 type=TxtMsg route=flood hops=2 snr=5.00 rssi=-100.00 airtime_ms=3
@1 1 event=heard hash=0001000000000000 type=TxtMsg route=flood hops=2 snr=5.00 rssi=-100.00 airtime_ms=3
@1 2 event=damaged airtime_ms=3
@1 3 event=summary seconds=300 heard=42 damaged=3 dropped=23 relayed=12 relayed_floods=10 came_back=4 sent=13 rx_ms=12345 tx_ms=3210
@1 3 event=drops Malformed=1 DuplicateFlood=22
@1 4 event=status battery_mv=3900 storage=ok
@1 5 event=start version=0.1.0 build=today
[3 log lines lost]
[0.005] warning: nothing can be saved
ver
  -> 0.1.0
@1 broken
@1 6 nothing=here
@2 7 event=heard
@2 8 event=heard
";
        assert_eq!(
            read(view, log),
            [
                "#0001 Text between two people, came through 2 repeaters. [-100.00 dBm, SNR 5.00 \
                 dB]",
                "A packet arrived damaged.",
                "In the last 5 min: heard 42, and 3 more were damaged. Dropped 23. Passed on 12, \
                 of which 10 were floods, and 4 of those came back through us. Sent 13 in all. \
                 Time on air: 3.2 s (1.0 %) sending, 12.3 s (4.1 %) receiving.",
                "Of those, dropped: 1 because it cannot be read, 22 because we had it already.",
                "Status: battery mv 3900, storage ok.",
                "The node has started, version 0.1.0.",
                "[3 log lines lost]",
                "[0.005] warning: nothing can be saved",
                "This log has the format 2, and this program knows only 1.",
            ]
        );
    }

    #[test]
    fn explains_each_thing_once() {
        let mut view = View {
            explains: true,
            ..View::default()
        };
        let log = "@1 1 event=dropped hash=0001000000000000 type=Ack route=flood hops=2 airtime_ms=3 reason=Loop";
        let texts = read(&mut view, log);
        assert_eq!(texts.len(), 4, "{texts:?}");
        assert!(texts[1].contains("acknowledgement says") && texts[3].contains("too often"));
        let other = log.replace("hash=0001", "hash=0002");
        assert_eq!(read(&mut view, &other).len(), 1);
    }

    /// Whatever a file contains, it is no reason to stop, and reaches the terminal as text only.
    #[test]
    fn strange_lines_do_no_harm() {
        let view = &mut View::default();
        let log = "\
[\u{1b}[2J
@
@1
@1 x y
@1 1 event=path hash=\u{1b} path_size=99999999999999999999 path=\u{e9}\u{e9}1..
@1 1 event=advert hash=\u{1b} key=\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9} name=\u{1b}c
@1 1 event=sent hash=\u{1b} type=Advert route=flood hops=-1
@1 1 event=trace hash=\u{e9}\u{e9}\u{e9} route=\u{e9} route_size=0
@1 1 event=\u{1b}c x=\u{1b}c";
        for text in read(view, log) {
            assert!(!text.contains(char::is_control), "{text:?}");
        }
    }
}
