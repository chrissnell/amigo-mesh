//! Who a prefix can be.

use std::collections::BTreeMap;
use std::fmt::Write;

use serde_json::Value;

/// Bytes of a key in an advert line of the log, in hex. That is enough to tell nodes apart.
const KEY_DIGITS: usize = 12;
/// More candidates are only counted.
const MOST_SHOWN: usize = 3;
const EARTH_RADIUS_KM: f64 = 6371.0;

/// Degrees.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub latitude: f64,
    pub longitude: f64,
}

impl Place {
    /// Zeros mean that there is no position, as in MeshCore.
    pub fn new(latitude: f64, longitude: f64) -> Option<Self> {
        let is_place = latitude.abs() <= 90.0
            && longitude.abs() <= 180.0
            && (latitude, longitude) != (0.0, 0.0);
        is_place.then_some(Self {
            latitude,
            longitude,
        })
    }

    pub fn parse(text: &str) -> Option<Self> {
        let (latitude, longitude) = text.split_once(',')?;
        Self::new(
            latitude.trim().parse().ok()?,
            longitude.trim().parse().ok()?,
        )
    }

    fn km_to(self, other: Self) -> f64 {
        let [from, to] = [self, other].map(|place| place.latitude.to_radians());
        let north = (to - from) / 2.0;
        let east = (other.longitude - self.longitude).to_radians() / 2.0;
        let part = north.sin().powi(2) + from.cos() * to.cos() * east.sin().powi(2);
        2.0 * EARTH_RADIUS_KM * part.sqrt().min(1.0).asin()
    }
}

struct Node {
    name: String,
    place: Option<Place>,
}

/// Every node that is known, from adverts in the log and from a saved map.
#[derive(Default)]
pub struct Names {
    /// By the start of the key, in capitals.
    nodes: BTreeMap<String, Node>,
    /// Nodes farther from here than this many kilometres are left out.
    pub near: Option<(Place, f64)>,
}

impl Names {
    /// The newest name counts.
    pub fn learn(&mut self, key: &str, name: Option<&str>, place: Option<Place>) {
        let Some(key) = key.get(..KEY_DIGITS) else {
            return;
        };
        if !key.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return;
        }
        let key = key.to_uppercase();
        let name = name.map(clean).filter(|name| !name.is_empty());
        let node = self.nodes.entry(key.clone()).or_insert(Node {
            name: key,
            place: None,
        });
        if let Some(name) = name {
            node.name = name;
        }
        node.place = place.or(node.place);
    }

    /// Reads a copy of the list behind the public map. Returns how many nodes were in it.
    pub fn read_map(&mut self, json: &str) -> Result<usize, String> {
        let value: Value = serde_json::from_str(json).map_err(|error| error.to_string())?;
        // Either the list itself, or an object around it.
        let list = match &value {
            Value::Array(list) => Some(list),
            Value::Object(fields) => fields.values().find_map(Value::as_array),
            _ => None,
        };
        let mut count = 0;
        for node in list.ok_or("there is no list of nodes in it")? {
            let Some(key) = node["public_key"].as_str() else {
                continue;
            };
            let degrees = |field: &str| node[field].as_f64();
            let place = degrees("adv_lat").zip(degrees("adv_lon"));
            let place = place.and_then(|(latitude, longitude)| Place::new(latitude, longitude));
            self.learn(key, node["adv_name"].as_str(), place);
            count += 1;
        }
        if count == 0 {
            return Err("no node in it has a public_key".into());
        }
        Ok(count)
    }

    /// A prefix in hex, and all that is known about whose it is. With six bytes or more, a name
    /// stands alone. With fewer, other nodes can have the same prefix, also some that nobody here
    /// knows, so it gets a question mark.
    pub fn show(&self, prefix: &str) -> String {
        if let Some(key) = prefix.get(..KEY_DIGITS) {
            let node = self.nodes.get(key);
            return node.map_or_else(|| key.into(), |node| node.name.clone());
        }
        let after = self.nodes.range(prefix.to_owned()..);
        let all: Vec<_> = after
            .take_while(|(key, _)| key.starts_with(prefix))
            .map(|(_, node)| node)
            .filter(|node| self.is_near(node))
            .collect();
        match all.as_slice() {
            [] => prefix.into(),
            _ if prefix.is_empty() => "?".into(),
            [node] => format!("{prefix} ({}?)", node.name),
            [first, rest @ ..] if all.len() <= MOST_SHOWN => {
                let mut text = format!("{prefix} (one of {}: {}", all.len(), first.name);
                for node in rest {
                    let _ = write!(text, ", {}", node.name);
                }
                text + ")"
            }
            _ => format!("{prefix} (one of {})", all.len()),
        }
    }

    /// A node that does not say where it is can be anywhere, also near.
    fn is_near(&self, node: &Node) -> bool {
        match (self.near, node.place) {
            (Some((here, km)), Some(place)) => here.km_to(place) <= km,
            _ => true,
        }
    }
}

/// Names come from strangers, and a terminal obeys control characters.
pub fn clean(name: &str) -> String {
    let shown = |c: char| {
        !c.is_control()
            && !matches!(c, '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
    };
    name.chars()
        .filter(|c| shown(*c))
        .collect::<String>()
        .trim()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HERE: Place = Place {
        latitude: 10.0,
        longitude: 20.0,
    };

    fn names() -> Names {
        let mut names = Names::default();
        let far = Place::new(11.0, 20.0);
        for (key, name, place) in [
            ("A10000000001", "Hill", Some(HERE)),
            ("A10000000002", "Lake", far),
            ("A1FF00000003", "Mill", None),
            ("B20000000004", "Pier", far),
            ("C3000000000500FF", "Tower", None),
        ] {
            names.learn(key, Some(name), place);
        }
        names
    }

    #[test]
    fn every_candidate_is_shown_or_counted() {
        let mut names = names();
        for (prefix, shown) in [
            ("A1", "A1 (one of 3: Hill, Lake, Mill)"),
            ("A100", "A100 (one of 2: Hill, Lake)"),
            ("A1FF", "A1FF (Mill?)"),
            ("B2", "B2 (Pier?)"),
            ("D4", "D4"),
            ("A10000000002", "Lake"),
            ("A10000000009", "A10000000009"),
            ("C3000000000500FF00", "Tower"),
        ] {
            assert_eq!(names.show(prefix), shown);
        }
        names.learn("A12200000006", None, None);
        assert_eq!(names.show("A1"), "A1 (one of 4)");
        assert_eq!(names.show("A122"), "A122 (A12200000006?)");
    }

    #[test]
    fn far_nodes_are_left_out_only_on_request() {
        let mut names = names();
        // One degree of latitude is 111 km.
        names.near = Some((HERE, 112.0));
        assert_eq!(names.show("A1"), "A1 (one of 3: Hill, Lake, Mill)");
        names.near = Some((HERE, 110.0));
        assert_eq!(names.show("A1"), "A1 (one of 2: Hill, Mill)");
        assert_eq!(names.show("B2"), "B2");
        // A whole key is no guess.
        assert_eq!(names.show("B20000000004"), "Pier");
    }

    #[test]
    fn reads_a_saved_map() {
        let list = r#"[
            {"public_key":"a1b2c3d4e5f60718","type":2,"adv_name":"Hill Top","adv_lat":1.5,"adv_lon":2},
            {"public_key":"a1b2","adv_name":"too short"},
            {"adv_name":"no key"},
            {"public_key":"b1b2c3d4e5f60718","adv_name":"\u001b[2Jred\u202e","adv_lat":null}
        ]"#;
        for json in [list.into(), format!(r#"{{"when":1,"nodes":{list}}}"#)] {
            let mut names = Names::default();
            assert_eq!(names.read_map(&json), Ok(3));
            assert_eq!(names.show("A1"), "A1 (Hill Top?)");
            assert_eq!(names.show("B1"), "B1 ([2Jred?)");
        }
        for wrong in ["", "{}", "[]", "[1]", "7", "[{}]"] {
            assert!(Names::default().read_map(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn places() {
        assert_eq!(Place::parse("10, 20"), Some(HERE));
        for wrong in ["", "10", "0,0", "91,0", "1,181", "nan,1", "a,b"] {
            assert_eq!(Place::parse(wrong), None, "{wrong}");
        }
    }
}
