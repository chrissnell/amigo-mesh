//! One plain sentence for everything that a line can name.

pub fn packet_type(name: &str) -> Option<&'static str> {
    Some(match name {
        "Req" => {
            "A request asks a node for something, such as its status. Only the two nodes can read it."
        }
        "Response" => {
            "An answer goes back to whoever sent the request. Only the two nodes can read it."
        }
        "TxtMsg" => {
            "A text goes to one person. Only the two can read it, and others see one byte of each key."
        }
        "Ack" => "An acknowledgement says that a message has arrived. It is only a number.",
        "Advert" => {
            "With an advert, a node tells everybody its key and name. It is signed, so that nobody else can send it in this name."
        }
        "GrpTxt" => "A channel message is for everybody who has the key of the channel.",
        "GrpData" => {
            "Channel data comes from a program, for everybody who has the key of the channel."
        }
        "AnonReq" => {
            "A login or a first request has the whole key of its sender, because the other node may not know it yet."
        }
        "Path" => {
            "A path message tells a node which way its messages can take, so that they need not go everywhere."
        }
        "Trace" => {
            "A trace goes along a route, and each repeater adds how well it heard the one before."
        }
        "Multipart" => {
            "This is one part of several, most often an acknowledgement that is sent more than once."
        }
        "Control" => "Control packets find the nodes nearby. They are not encrypted.",
        "RawCustom" => "The contents belong to some application, and can be anything.",
        "Reserved12" | "Reserved13" | "Reserved14" => {
            "MeshCore has not said yet what this type is for."
        }
        "unknown" => "This version of the protocol is not known here.",
        _ => return None,
    })
}

pub fn route(name: &str) -> Option<&'static str> {
    Some(match name {
        "flood" => {
            "A flood goes everywhere: each repeater that hears it adds its own prefix and sends it once."
        }
        "direct" => {
            "A direct packet names its repeaters in advance, and each one takes itself off the list."
        }
        "unknown" => "How it travels cannot be read.",
        _ => return None,
    })
}

/// What [`drop_reason`] explains, in a few words.
pub fn drop_in_short(name: &str) -> Option<&'static str> {
    Some(match name {
        "Malformed" => "it cannot be read",
        "NotForUs" => "it was for another node",
        "DuplicateFlood" | "DuplicateDirect" => "we had it already",
        "Reflected" => "it was our own",
        "BadCheck" => "no key of ours opens it",
        "BadSignature" => "its signature is wrong",
        "OverLimit" => "too many of its kind came",
        "HeldFull" => "too many packets were waiting",
        "RelayOff" => "relaying is off",
        "HopLimit" => "it had come too far",
        "PathFull" => "its path is full",
        "Loop" => "it had been here before",
        "Region" => "we do not relay for its region",
        "QueueFull" => "too many packets were waiting to be sent",
        "Airtime" => "our time on air was used up",
        "RadioFailed" => "the radio did not send it",
        _ => return None,
    })
}

pub fn drop_reason(name: &str) -> Option<&'static str> {
    Some(match name {
        "Malformed" => {
            "Its contents do not have the form that they should have, so nothing can be done with it."
        }
        "NotForUs" => "It is a direct packet, and another repeater or node is next on its list.",
        "DuplicateFlood" => {
            "In a flood, the same packet comes from each repeater nearby, and only the first one counts. This is normal."
        }
        "DuplicateDirect" => {
            "The same direct packet was here before, for example because its sender tried again."
        }
        "Reflected" => {
            "Somebody sent a packet of this node back to it, which must not be taken for a new one."
        }
        "BadCheck" => {
            "It is encrypted with a key that this node does not have, and it was not one to relay."
        }
        "BadSignature" => {
            "An advert must be signed with the key that it names. This one was damaged or is not genuine."
        }
        "OverLimit" => {
            "To stay free for others, the node takes only so many packets of one kind in some time."
        }
        "HeldFull" => {
            "Some packets wait before they are looked at, and there was no room for another."
        }
        "RelayOff" => {
            "This node would have had to relay it, and is not allowed to or is told not to."
        }
        "HopLimit" => "The settings say through how many repeaters a flood may have come.",
        "PathFull" => "The list of repeaters in it has no room for another.",
        "Loop" => {
            "The prefix of this node is in its path too often. With prefixes of one byte, that can also be other nodes."
        }
        "Region" => {
            "The node does not know the region of this flood, or is told not to relay for it."
        }
        "QueueFull" => "The node had as many packets to send as it can keep.",
        "Airtime" => {
            "The node may transmit only for a part of the time, and that part was used up."
        }
        "RadioFailed" => "It was to be relayed, but the radio could not send it.",
        _ => return None,
    })
}

pub const THROUGH_US: &str = "A copy came through us if its path begins with the whole path that we sent, with our prefix last. Another node with the same prefix at the same place looks the same.";
pub const SIGNATURE: &str = "The signature shows that the owner of the key has made the advert. It does not show that the name or the position is true.";
pub const RELAYED: &str =
    "Before it passes something on, a repeater waits a random time, so that not all send at once.";

#[cfg(test)]
mod tests {
    use amigo_core::DropReason;
    use amigo_proto::PayloadType;

    use super::*;

    fn is_sentence(text: Option<&str>) -> bool {
        text.is_some_and(|text| text.ends_with('.') && text.len() > 20)
    }

    #[test]
    fn all_that_a_node_can_log_is_explained() {
        for bits in 0..16 {
            let name = format!("{:?}", PayloadType::from_bits(bits));
            assert!(is_sentence(packet_type(&name)), "{name}");
        }
        for name in ["flood", "direct", "unknown"] {
            assert!(is_sentence(route(name)), "{name}");
        }
        for reason in DropReason::ALL {
            let name = format!("{reason:?}");
            assert!(is_sentence(drop_reason(&name)), "{name}");
            assert!(drop_in_short(&name).is_some(), "{name}");
        }
    }
}
