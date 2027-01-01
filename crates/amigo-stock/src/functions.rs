//! Single functions of stock, called with explicit inputs: a reference for tests of other code.

use std::ffi::{CString, c_char, c_int};

use crate::api::{FunctionApi, RawClient, RawPacketSpec};
use crate::library::{Lease, find};
use crate::{Error, Version, build};

/// The largest payload of a packet.
const MAX_PAYLOAD: usize = 184;

/// A loaded copy of the function library.
///
/// Most functions depend only on their arguments. The region table, the clients, the radio settings, the
/// noise floor and the receive activity are state of this copy.
///
/// Inputs longer than any packet can hold panic, because they are mistakes in the test.
pub struct Functions {
    api: FunctionApi, // before the lease, so the file is closed before its slot is free again
    _lease: Lease,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyPair {
    pub public: [u8; 32],
    pub private: [u8; 64],
}

/// A row of `ClientACL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Client {
    pub key: [u8; 32],
    pub permissions: u8,
    /// Logged in with the guest or read-only password. Always false in v1.18.0, which does not
    /// keep these apart.
    pub shared_login: bool,
    pub last_activity: u32,
}

/// Limits of a repeater on the hops of floods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HopLimits {
    pub all: u8,
    pub unscoped: u8,
    pub adverts: u8,
}

/// `mesh::ReplyRoute`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyRoute {
    PathReturn,
    DirectSupplied,
    DirectOutPath,
    Flood,
}

/// `mesh::ReplyScope`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyScope {
    Request,
    Default,
    None,
}

/// `PacketMillis`: how long a receiver waits for a header, and then for the end of the packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketLimits {
    pub preamble_ms: u32,
    pub payload_ms: u32,
}

/// The ways stock's text commands read a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliNumber {
    Strtof,
    /// `atof`, stored in a `float`.
    Atof,
    Atoi,
    /// CommonCLI's own `_atoi`: digits only.
    Digits,
    /// `StrHelper::fromHex`
    Hex,
}

/// A packet for [`Functions::packet`]. Fields that a payload type does not use are ignored.
#[derive(Clone, Copy, Debug, Default)]
pub struct PacketSpec<'a> {
    /// Payload type, 0 to 15.
    pub kind: u8,
    /// Route type: 0 flood with region, 1 flood, 2 direct, 3 direct with region (zero hops only).
    pub route: u8,
    /// Floods: path bytes for each hop, 1 to 3.
    pub hash_size: u8,
    /// Direct: the packed path length byte. For a trace, the number of path bytes.
    pub path_len: u8,
    pub path: &'a [u8],
    /// For the types that carry a sender: its private key.
    pub sender: Option<&'a [u8; 64]>,
    pub peer: Option<&'a [u8; 32]>,
    pub channel: Option<&'a [u8; 32]>,
    pub region_key: Option<&'a [u8; 16]>,
    /// What goes in: plain text, app data of an advert, acknowledgement, or bytes sent as they are.
    pub plain: &'a [u8],
    /// PATH: the path that is returned, and the type of `plain`.
    pub returned_path_len: u8,
    pub returned_path: &'a [u8],
    pub extra_type: u8,
    /// MULTIPART: how many more follow.
    pub remaining: u8,
    /// ADVERT
    pub time: u32,
    /// TRACE
    pub tag: u32,
    pub auth: u32,
    pub flags: u8,
    /// PATH without `plain` ends in four "random" bytes, counting up from this one.
    pub random: u8,
}

fn text(s: &str) -> CString {
    CString::new(s).expect("text for stock has no zero byte")
}

fn id(raw: c_int) -> Option<u16> {
    u16::try_from(raw).ok()
}

impl Functions {
    pub fn open(version: Version) -> Result<Functions, Error> {
        let lease = Lease::take(&find(&build::libraries_dir(version), "stockfn")?)?;
        Ok(Functions {
            api: FunctionApi::load(&lease.file)?,
            _lease: lease,
        })
    }

    // SAFETY of all calls below: the copy is loaded, and `Functions` is not `Sync`, so calls do not overlap.
    // Arrays have the sizes given in functions.h, and slices are passed with their own length. Lengths are
    // checked here wherever stock copies into a buffer of fixed size.

    /// SHA-256 of `a` followed by `b`, cut to `N` bytes.
    pub fn sha256<const N: usize>(&self, a: &[u8], b: &[u8]) -> [u8; N] {
        assert!(N <= 32);
        let mut out = [0; N];
        // SAFETY: see above.
        unsafe {
            (self.api.sha256)(
                a.as_ptr(),
                a.len(),
                b.as_ptr(),
                b.len(),
                out.as_mut_ptr(),
                N,
            )
        };
        out
    }

    /// The hash by which a packet is recognised. `path_len` counts only for a trace.
    pub fn packet_hash(&self, header: u8, path_len: u8, payload: &[u8]) -> [u8; 8] {
        assert!(payload.len() <= MAX_PAYLOAD);
        let mut out = [0; 8];
        // SAFETY: see above.
        unsafe {
            (self.api.packet_hash)(
                header,
                path_len,
                payload.as_ptr(),
                payload.len(),
                out.as_mut_ptr(),
            )
        };
        out
    }

    /// `Utils::encryptThenMAC`: 2 check bytes, then the ciphertext.
    pub fn seal(&self, secret: &[u8; 32], plain: &[u8]) -> Vec<u8> {
        assert!(plain.len() <= MAX_PAYLOAD);
        let mut out = vec![0; 2 + plain.len().next_multiple_of(16)];
        // SAFETY: see above. The output is the plain text rounded up to whole blocks, and 2 bytes.
        let n = unsafe {
            (self.api.seal)(
                secret.as_ptr(),
                plain.as_ptr(),
                plain.len(),
                out.as_mut_ptr(),
            )
        };
        out.truncate(n as usize);
        out
    }

    /// `Utils::MACThenDecrypt`. The result keeps the padding.
    pub fn open_sealed(&self, secret: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
        assert!(sealed.len() <= MAX_PAYLOAD);
        let mut out = vec![0; MAX_PAYLOAD];
        // SAFETY: see above. The output is never longer than the input.
        let n = unsafe {
            (self.api.open)(
                secret.as_ptr(),
                sealed.as_ptr(),
                sealed.len(),
                out.as_mut_ptr(),
            )
        };
        out.truncate(usize::try_from(n).unwrap_or(0));
        (!out.is_empty()).then_some(out)
    }

    pub fn key_pair(&self, seed: &[u8; 32]) -> KeyPair {
        let mut pair = KeyPair {
            public: [0; 32],
            private: [0; 64],
        };
        // SAFETY: see above.
        unsafe {
            (self.api.keypair)(
                seed.as_ptr(),
                pair.public.as_mut_ptr(),
                pair.private.as_mut_ptr(),
            )
        };
        pair
    }

    pub fn public_key(&self, private: &[u8; 64]) -> [u8; 32] {
        let mut out = [0; 32];
        // SAFETY: see above.
        unsafe { (self.api.public_key)(private.as_ptr(), out.as_mut_ptr()) };
        out
    }

    /// `LocalIdentity::validatePrivateKey`
    pub fn key_valid(&self, private: &[u8; 64]) -> bool {
        // SAFETY: see above.
        unsafe { (self.api.key_valid)(private.as_ptr()) != 0 }
    }

    pub fn shared_secret(&self, private: &[u8; 64], other: &[u8; 32]) -> [u8; 32] {
        let mut out = [0; 32];
        // SAFETY: see above.
        unsafe { (self.api.shared_secret)(private.as_ptr(), other.as_ptr(), out.as_mut_ptr()) };
        out
    }

    pub fn sign(&self, private: &[u8; 64], message: &[u8]) -> [u8; 64] {
        let mut out = [0; 64];
        // SAFETY: see above.
        unsafe {
            (self.api.sign)(
                private.as_ptr(),
                message.as_ptr(),
                message.len(),
                out.as_mut_ptr(),
            )
        };
        out
    }

    pub fn verify(&self, public: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
        // SAFETY: see above.
        unsafe {
            (self.api.verify)(
                public.as_ptr(),
                message.as_ptr(),
                message.len(),
                signature.as_ptr(),
            ) != 0
        }
    }

    /// A 16-byte channel key is followed by 16 zero bytes.
    pub fn channel_hash(&self, secret: &[u8; 32]) -> u8 {
        let mut out = [0];
        // SAFETY: see above.
        unsafe { (self.api.channel_hash)(secret.as_ptr(), out.as_mut_ptr()) };
        out[0]
    }

    /// The code that a chat node waits for after it sent a plain text. `None` if stock refuses the text.
    pub fn expected_ack(
        &self,
        sender: &[u8; 64],
        to: &[u8; 32],
        time: u32,
        attempt: u8,
        message: &str,
    ) -> Option<[u8; 4]> {
        let message = text(message);
        let mut out = [0; 4];
        // SAFETY: see above.
        let n = unsafe {
            (self.api.text_expected_ack)(
                sender.as_ptr(),
                to.as_ptr(),
                time,
                attempt,
                message.as_ptr(),
                out.as_mut_ptr(),
            )
        };
        (n > 0).then_some(out)
    }

    /// The acknowledgement that a chat node sends for a decrypted text: time, type byte, text. Empty if it
    /// sends none.
    pub fn text_ack(&self, receiver: &[u8; 64], sender: &[u8; 32], data: &[u8]) -> Vec<u8> {
        assert!(data.len() <= 167, "longer than any text");
        let mut out = vec![0; 6];
        // SAFETY: see above.
        let n = unsafe {
            (self.api.text_ack)(
                receiver.as_ptr(),
                sender.as_ptr(),
                data.as_ptr(),
                data.len(),
                out.as_mut_ptr(),
            )
        };
        out.truncate(usize::try_from(n).unwrap_or(0));
        out
    }

    /// The frame that stock's own functions make and send, or `None` if they refuse.
    pub fn packet(&self, spec: &PacketSpec<'_>) -> Option<Vec<u8>> {
        fn or_null<const N: usize>(array: Option<&[u8; N]>) -> *const u8 {
            array.map_or(std::ptr::null(), |a| a.as_ptr())
        }
        let packed = |len: u8| usize::from(len & 63) * (usize::from(len >> 6) + 1);
        let path_bytes = if spec.kind == 9 {
            spec.path_len.into()
        } else {
            packed(spec.path_len)
        };
        assert!(
            spec.route < 2 || spec.path.len() >= path_bytes && path_bytes <= 64,
            "path too short"
        );
        assert!(
            spec.returned_path.len() >= packed(spec.returned_path_len),
            "returned path too short"
        );
        assert!(spec.returned_path_len >> 6 < 3);
        assert!(
            spec.channel.is_some() || !matches!(spec.kind, 5 | 6),
            "a channel packet needs a channel"
        );
        let raw = RawPacketSpec {
            kind: spec.kind,
            route: spec.route,
            hash_size: spec.hash_size,
            path_len: spec.path_len,
            returned_path_len: spec.returned_path_len,
            extra_type: spec.extra_type,
            remaining: spec.remaining,
            flags: spec.flags,
            random: spec.random,
            time: spec.time,
            tag: spec.tag,
            auth: spec.auth,
            sender_prv: or_null(spec.sender),
            peer_pub: or_null(spec.peer),
            channel: or_null(spec.channel),
            region_key: or_null(spec.region_key),
            path: spec.path.as_ptr(),
            returned_path: spec.returned_path.as_ptr(),
            plain: spec.plain.as_ptr(),
            plain_n: spec.plain.len(),
        };
        let mut out = vec![0; 255];
        // SAFETY: see above. `raw` lives until the end of the call.
        let n = unsafe { (self.api.packet)(&raw, out.as_mut_ptr(), out.len()) };
        out.truncate(usize::try_from(n).ok()?);
        Some(out)
    }

    // Regions.

    pub fn region_key(&self, name: &str) -> [u8; 16] {
        let mut out = [0; 16];
        let name = text(name);
        // SAFETY: see above.
        unsafe { (self.api.region_key)(name.as_ptr(), out.as_mut_ptr()) };
        out
    }

    /// On air the low byte goes first.
    pub fn transport_code(&self, key: &[u8; 16], kind: u8, payload: &[u8]) -> u16 {
        assert!(payload.len() <= MAX_PAYLOAD);
        // SAFETY: see above.
        unsafe { (self.api.transport_code)(key.as_ptr(), kind, payload.as_ptr(), payload.len()) }
    }

    /// Empties the region table. Id 0 is always the wildcard, `*`.
    pub fn region_reset(&mut self) {
        // SAFETY: see above.
        unsafe { (self.api.region_reset)() }
    }

    /// Adds a region, or moves a known one. `None` for a bad name, a bad parent, or a full table.
    pub fn region_put(&mut self, name: &str, parent: u16) -> Option<u16> {
        let name = text(name);
        // SAFETY: see above.
        id(unsafe { (self.api.region_put)(name.as_ptr(), parent, 0) })
    }

    /// The same with a chosen id, as when a table is loaded.
    pub fn region_put_with_id(&mut self, name: &str, parent: u16, region: u16) -> Option<u16> {
        let name = text(name);
        // SAFETY: see above.
        id(unsafe { (self.api.region_put)(name.as_ptr(), parent, region) })
    }

    /// Flag 1 denies floods. A new region has it set.
    pub fn region_set_flags(&mut self, region: u16, flags: u8) -> bool {
        // SAFETY: see above.
        unsafe { (self.api.region_set_flags)(region, flags) == 0 }
    }

    pub fn region_set_home(&mut self, region: u16) -> bool {
        // SAFETY: see above.
        unsafe { (self.api.region_set_home)(region) == 0 }
    }

    pub fn region_set_default(&mut self, region: u16) -> bool {
        // SAFETY: see above.
        unsafe { (self.api.region_set_default)(region) == 0 }
    }

    pub fn region_home(&self) -> Option<u16> {
        // SAFETY: see above.
        id(unsafe { (self.api.region_home)() })
    }

    pub fn region_default(&self) -> Option<u16> {
        // SAFETY: see above.
        id(unsafe { (self.api.region_default)() })
    }

    pub fn region_remove(&mut self, region: u16) -> bool {
        // SAFETY: see above.
        unsafe { (self.api.region_remove)(region) == 0 }
    }

    pub fn region_find(&self, name: &str) -> Option<u16> {
        let name = text(name);
        // SAFETY: see above.
        id(unsafe { (self.api.region_find)(name.as_ptr()) })
    }

    pub fn region_find_prefix(&self, prefix: &str) -> Option<u16> {
        let prefix = text(prefix);
        // SAFETY: see above.
        id(unsafe { (self.api.region_find_prefix)(prefix.as_ptr()) })
    }

    /// The region of a flood that carries `code`, among those without a flag of `deny_mask`.
    pub fn region_match(&self, code: u16, kind: u8, payload: &[u8], deny_mask: u8) -> Option<u16> {
        assert!(payload.len() <= MAX_PAYLOAD);
        // SAFETY: see above.
        id(unsafe {
            (self.api.region_match)(code, kind, payload.as_ptr(), payload.len(), deny_mask)
        })
    }

    /// The table as the command `region` prints it, cut to fit `max` bytes with a final zero.
    pub fn region_export(&self, max: usize) -> String {
        // SAFETY: see above.
        self.string(max, |out, n| unsafe { (self.api.region_export)(out, n) })
    }

    /// Names separated by commas, as in the reply to an anonymous region request.
    pub fn region_names(&self, max: usize, deny_mask: u8, invert: bool) -> String {
        assert!(max >= 3, "stock always writes the wildcard");
        // SAFETY: see above.
        self.string(max, |out, n| unsafe {
            (self.api.region_names)(out, n, deny_mask, invert.into())
        })
    }

    fn string(&self, max: usize, fill: impl FnOnce(*mut c_char, usize) -> c_int) -> String {
        let mut out = vec![0u8; max];
        let n = usize::try_from(fill(out.as_mut_ptr().cast(), max)).unwrap_or(0);
        out.truncate(n.min(max));
        String::from_utf8_lossy(&out).into_owned()
    }

    // Policy.

    pub fn hop_limit_exceeded(
        &self,
        header: u8,
        path_len: u8,
        code: u16,
        limits: HopLimits,
    ) -> bool {
        // SAFETY: see above.
        unsafe {
            (self.api.hop_limit_exceeded)(
                header,
                path_len,
                code,
                limits.all,
                limits.unscoped,
                limits.adverts,
            ) != 0
        }
    }

    pub fn reply_route(&self, by_flood: bool, supplied_path: bool, out_path: bool) -> ReplyRoute {
        // SAFETY: see above.
        match unsafe {
            (self.api.reply_route)(by_flood.into(), supplied_path.into(), out_path.into())
        } {
            0 => ReplyRoute::PathReturn,
            1 => ReplyRoute::DirectSupplied,
            2 => ReplyRoute::DirectOutPath,
            _ => ReplyRoute::Flood,
        }
    }

    pub fn reply_scope(
        &self,
        request_known: bool,
        request_unscoped_flood: bool,
        default_known: bool,
    ) -> ReplyScope {
        // SAFETY: see above.
        match unsafe {
            (self.api.reply_scope)(
                request_known.into(),
                request_unscoped_flood.into(),
                default_known.into(),
            )
        } {
            0 => ReplyScope::Request,
            1 => ReplyScope::Default,
            _ => ReplyScope::None,
        }
    }

    // Clients.

    pub fn clients_reset(&mut self) {
        // SAFETY: see above.
        unsafe { (self.api.clients_reset)() }
    }

    /// `ClientACL::putClient`. A known client stays as it is, and a new one has activity 0. False if the
    /// table is full.
    pub fn client_put(&mut self, key: &[u8; 32], permissions: u8, shared_login: bool) -> bool {
        // SAFETY: see above.
        unsafe { (self.api.client_put)(key.as_ptr(), permissions, shared_login.into()) != 0 }
    }

    /// What a login or a request does with the time. False if the client is unknown.
    pub fn client_set_activity(&mut self, key: &[u8; 32], time: u32) -> bool {
        // SAFETY: see above.
        unsafe { (self.api.client_set_activity)(key.as_ptr(), time) != 0 }
    }

    /// `ClientACL::applyPermissions`, the command `setperm`. The start of the key is enough to remove a
    /// client.
    pub fn client_set_permissions(&mut self, key: &[u8], permissions: u8) -> bool {
        assert!(key.len() <= 32);
        // SAFETY: see above.
        unsafe { (self.api.client_set_permissions)(key.as_ptr(), key.len(), permissions) != 0 }
    }

    /// All clients, in stock's order.
    pub fn clients(&self) -> Vec<Client> {
        let row = |index| {
            let mut raw = RawClient::default();
            // SAFETY: see above.
            let found = unsafe { (self.api.client_get)(index, &mut raw) } != 0;
            found.then_some(Client {
                key: raw.key,
                permissions: raw.permissions,
                shared_login: raw.shared_login != 0,
                last_activity: raw.last_activity,
            })
        };
        (0..).map_while(row).collect()
    }

    // Radio timing.

    /// Sets what `packet_score` and `relay_delay_max` go by. `cr` is 5 to 8.
    pub fn set_radio(&mut self, bw_khz: f32, sf: u8, cr: u8) {
        // SAFETY: see above.
        unsafe { (self.api.set_radio)(bw_khz, sf, cr) }
    }

    /// `len` is the whole frame.
    pub fn packet_score(&self, snr_db: f32, len: usize) -> f32 {
        // SAFETY: see above.
        unsafe { (self.api.packet_score)(snr_db, len as c_int) }
    }

    /// A repeater's delay before it handles a flood, in ms, with `rxdelay` = `base`. Stock handles it at
    /// once below 50, and cuts it at 32000.
    pub fn rx_delay(&self, base: f32, score: f32, airtime_ms: u32) -> i32 {
        // SAFETY: see above.
        unsafe { (self.api.rx_delay)(base, score, airtime_ms) }
    }

    /// The longest delay a repeater picks before it relays; it picks evenly from 0 to this, inclusive.
    /// `factor` is `txdelay`, or `direct.txdelay` for a direct packet.
    pub fn relay_delay_max(
        &self,
        direct: bool,
        factor: f32,
        path_len: u8,
        payload_len: usize,
    ) -> u32 {
        assert!(payload_len <= MAX_PAYLOAD);
        // SAFETY: see above.
        unsafe { (self.api.relay_delay_max)(direct.into(), factor, path_len, payload_len) }
    }

    /// `RadioLibWrapper::calcMaxPacketMillis`, with stock's preamble for the spreading factor.
    pub fn packet_limits(&mut self, bw_khz: f32, sf: u8, cr: u8) -> PacketLimits {
        let mut limits = PacketLimits {
            preamble_ms: 0,
            payload_ms: 0,
        };
        // SAFETY: see above.
        unsafe {
            (self.api.packet_limits)(
                bw_khz,
                sf,
                cr,
                &mut limits.preamble_ms,
                &mut limits.payload_ms,
            )
        };
        limits
    }

    /// RadioLib's time on air in µs: explicit header, checksum on, low data rate setting chosen by RadioLib.
    pub fn time_on_air_us(&self, bw_khz: f32, sf: u8, cr: u8, preamble: u16, len: usize) -> u32 {
        // SAFETY: see above.
        unsafe { (self.api.time_on_air)(bw_khz, sf, cr, preamble.into(), len) }
    }

    pub fn noise_reset(&mut self) {
        // SAFETY: see above.
        unsafe { (self.api.noise_reset)() }
    }

    /// One pass of the noise floor code with this signal strength. `restart` asks for a new measurement
    /// first, as stock does every 2 s. Returns the floor.
    pub fn noise_sample(&mut self, rssi_dbm: f32, restart: bool) -> i32 {
        // SAFETY: see above.
        unsafe { (self.api.noise_sample)(rssi_dbm, restart.into()) }
    }

    /// Starts a new `CustomSX1262` with these limits.
    pub fn activity_start(&mut self, limits: PacketLimits) {
        // SAFETY: see above.
        unsafe { (self.api.activity_start)(limits.preamble_ms, limits.payload_ms) }
    }

    /// `CustomSX1262::isReceiving` with these interrupt flags in the chip. Returns its answer and the flags
    /// it cleared.
    pub fn activity(&mut self, now_ms: u32, irq_flags: u16) -> (bool, u16) {
        let mut cleared = 0;
        // SAFETY: see above.
        let receiving = unsafe { (self.api.activity)(now_ms, irq_flags, &mut cleared) } != 0;
        (receiving, cleared)
    }

    /// The SPI commands that change the chip while stock starts it, with the Heltec V4's settings.
    pub fn chip_start_commands(&self) -> Vec<Vec<u8>> {
        // SAFETY: see above.
        commands(|out, n| unsafe { (self.api.chip_start_log)(out, n) })
    }

    /// The same for a change of radio settings.
    pub fn chip_params_commands(&self, freq_mhz: f32, bw_khz: f32, sf: u8, cr: u8) -> Vec<Vec<u8>> {
        // SAFETY: see above.
        commands(|out, n| unsafe { (self.api.chip_params_log)(freq_mhz, bw_khz, sf, cr, out, n) })
    }

    // Telemetry and numbers.

    /// One telemetry value as CayenneLPP writes it. `kind` is its type number. `None` for an unknown type.
    pub fn telemetry(&self, channel: u8, kind: u8, value: [f64; 3]) -> Option<Vec<u8>> {
        let mut out = vec![0; 16];
        // SAFETY: see above.
        let n = unsafe {
            (self.api.telemetry)(channel, kind, value.as_ptr(), out.as_mut_ptr(), out.len())
        };
        out.truncate(usize::try_from(n).ok()?);
        Some(out)
    }

    pub fn parse_number(&self, how: CliNumber, number: &str) -> f64 {
        let number = text(number);
        // SAFETY: see above.
        unsafe { (self.api.parse_number)(how as c_int, number.as_ptr()) }
    }

    /// `StrHelper::ftoa`, up to 7 decimals.
    pub fn format_number(&self, v: f32) -> String {
        // SAFETY: see above.
        self.string(32, |out, n| unsafe {
            (self.api.format_number)(v, 0, out, n)
        })
    }

    /// `StrHelper::ftoa3`, up to 3 decimals. `None` where the number times 1000 does not fit an `int`.
    pub fn format_number_3(&self, v: f32) -> Option<String> {
        if (v * 1000.0).abs() >= 2_147_483_520.0 {
            return None;
        }
        // SAFETY: see above.
        Some(self.string(32, |out, n| unsafe {
            (self.api.format_number)(v, 1, out, n)
        }))
    }
}

fn commands(fill: impl FnOnce(*mut u8, usize) -> c_int) -> Vec<Vec<u8>> {
    let mut log = vec![0; 1 << 16];
    let n = usize::try_from(fill(log.as_mut_ptr(), log.len())).expect("stock starts its chip");
    let mut rest = &log[..n];
    let mut commands = Vec::new();
    while let Some((&len, tail)) = rest.split_first() {
        let (command, tail) = tail.split_at(len.into());
        commands.push(command.to_vec());
        rest = tail;
    }
    commands
}
