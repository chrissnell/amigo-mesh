//! One running stock node.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char};

use crate::api::NodeApi;
use crate::library::Lease;
use crate::{Error, StockLib};

/// Flash contents: path to bytes.
pub type Files = BTreeMap<String, Vec<u8>>;

/// The longest frame a radio sends or receives.
pub const MAX_FRAME: usize = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Run {
    Running,
    /// The program asked to reboot. Call [`StockNode::reboot`]; nothing else is useful.
    Reboot,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RadioFault {
    #[default]
    None,
    /// A send fails to start.
    SendRefused,
    /// A send starts and goes on air, but its end is never reported.
    SendStuck,
    /// Once receiving stops, for example to send, it cannot be started again.
    ReceiveDead,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RadioSettings {
    pub freq_mhz: f32,
    pub bw_khz: f32,
    pub sf: u8,
    /// 5 to 8, for 4/5 to 4/8.
    pub cr: u8,
    pub preamble: u16,
    pub power_dbm: i8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Queue {
    /// Packets left in the pool.
    pub free: usize,
    /// Packets waiting to be sent, now or later.
    pub waiting: usize,
    /// Stock's error flags: 1 pool empty, 2 channel busy too long, 4 receiver did not start.
    pub errors: u32,
}

/// A frame as stock's own decoder reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub header: u8,
    /// The packed byte: hop count in bits 0 to 5, hash size minus 1 in bits 6 and 7.
    pub path_len: u8,
    pub transport_codes: [u8; 4],
    pub path: Vec<u8>,
    pub payload: Vec<u8>,
}

/// A loaded copy of a program. Dropping it unloads the copy and erases its state.
///
/// Times are milliseconds since this node booted.
pub struct StockNode {
    api: NodeApi, // before `lease`, so the file is closed before its slot is free again
    lease: Lease,
    lib: StockLib,
    seed: u64,
    boots: u64,
    battery_mv: Option<u16>,
    sensors: Vec<(u8, u8, [f64; 3])>,
}

impl StockNode {
    /// Loads a private copy and runs stock's `setup()`. The seed fixes everything the node draws at random,
    /// its key included. `files` is its flash.
    pub fn boot(lib: &StockLib, seed: u64, files: Files) -> Result<StockNode, Error> {
        let lease = Lease::take(lib.path())?;
        let api = start(&lease, seed, 0, &files, None, &[])?;
        Ok(StockNode {
            api,
            lease,
            lib: lib.clone(),
            seed,
            boots: 0,
            battery_mv: None,
            sensors: Vec::new(),
        })
    }

    /// Starts again with the same flash, battery and sensors. The clock and everything in RAM are lost.
    pub fn reboot(self) -> Result<StockNode, Error> {
        let files = self.files();
        self.boot_again(files)
    }

    /// The same, with other flash contents, for example those before an interrupted save.
    pub fn reboot_with(self, files: Files) -> Result<StockNode, Error> {
        self.boot_again(files)
    }

    fn boot_again(self, files: Files) -> Result<StockNode, Error> {
        let StockNode {
            api,
            lease,
            lib,
            seed,
            boots,
            battery_mv,
            sensors,
        } = self;
        drop((api, lease)); // in this order
        let lease = Lease::take(lib.path())?;
        let boots = boots + 1;
        let api = start(&lease, seed, boots, &files, battery_mv, &sensors)?;
        Ok(StockNode {
            api,
            lease,
            lib,
            seed,
            boots,
            battery_mv,
            sensors,
        })
    }

    pub fn lib(&self) -> &StockLib {
        &self.lib
    }

    /// How often this node has rebooted.
    pub fn reboots(&self) -> u64 {
        self.boots
    }

    /// Stock's `loop()`, once.
    pub fn run(&mut self, ms: u64) -> Run {
        // SAFETY: see `NodeApi`: the copy is loaded and only this value uses it. So for all calls below.
        if unsafe { (self.api.run)(ms) } == 0 {
            Run::Running
        } else {
            Run::Reboot
        }
    }

    /// A frame ended at this node. Returns false if its radio was not receiving, or for more than 255 bytes.
    pub fn receive(&mut self, frame: &[u8], snr_db: f32, rssi_dbm: f32, crc_ok: bool) -> bool {
        // SAFETY: the pointer and length describe `frame`, which is copied.
        unsafe { (self.api.rx)(frame.as_ptr(), frame.len(), snr_db, rssi_dbm, crc_ok.into()) != 0 }
    }

    /// What the chip reports from now on: a packet arriving, a busy channel scan, signal strength.
    pub fn set_channel(&mut self, receiving: bool, scan_busy: bool, rssi_dbm: f32) {
        // SAFETY: plain values.
        unsafe { (self.api.channel)(receiving.into(), scan_busy.into(), rssi_dbm) }
    }

    /// The frame the node wants on air, once. Call [`Self::send_done`] when its airtime is over.
    pub fn take_frame(&mut self) -> Option<Vec<u8>> {
        let mut frame = vec![0; MAX_FRAME];
        // SAFETY: at most `frame.len()` bytes are written.
        let n = unsafe { (self.api.tx_take)(frame.as_mut_ptr(), frame.len()) };
        frame.truncate(usize::try_from(n).unwrap_or(0));
        (!frame.is_empty()).then_some(frame)
    }

    pub fn send_done(&mut self) {
        // SAFETY: no arguments.
        unsafe { (self.api.tx_done)() }
    }

    pub fn radio(&self) -> RadioSettings {
        let (mut freq_mhz, mut bw_khz) = (0.0, 0.0);
        let (mut sf, mut cr, mut preamble, mut power) = (0, 0, 0, 0);
        // SAFETY: six valid pointers to distinct locals.
        unsafe {
            (self.api.radio)(
                &mut freq_mhz,
                &mut bw_khz,
                &mut sf,
                &mut cr,
                &mut preamble,
                &mut power,
            )
        };
        RadioSettings {
            freq_mhz,
            bw_khz,
            sf: sf as u8,
            cr: cr as u8,
            preamble: preamble as u16,
            power_dbm: power as i8,
        }
    }

    /// Time on air with the current radio settings, from RadioLib.
    pub fn airtime_us(&self, len: usize) -> u32 {
        // SAFETY: a plain value.
        unsafe { (self.api.airtime_us)(len) }
    }

    pub fn set_radio_fault(&mut self, fault: RadioFault) {
        // SAFETY: a plain value.
        unsafe { (self.api.radio_fault)(fault as i32) }
    }

    /// Bytes to the USB port: text ending in `\r`, or frames for a companion.
    pub fn serial_in(&mut self, bytes: &[u8]) {
        // SAFETY: the pointer and length describe `bytes`, which are copied.
        unsafe { (self.api.serial_in)(bytes.as_ptr(), bytes.len()) }
    }

    /// Everything written to the USB port since the last call.
    pub fn serial_out(&mut self) -> Vec<u8> {
        let mut all = Vec::new();
        let mut part = [0; 4096];
        loop {
            // SAFETY: at most `part.len()` bytes are written, and their number is returned.
            let n = unsafe { (self.api.serial_out)(part.as_mut_ptr(), part.len()) };
            all.extend_from_slice(&part[..n]);
            if n < part.len() {
                return all;
            }
        }
    }

    pub fn files(&self) -> Files {
        let mut files = Files::new();
        let mut path = [0 as c_char; 256];
        for i in 0.. {
            // SAFETY: with room for no bytes, only the path is written, cut to fit and ended by a zero.
            let size = unsafe {
                (self.api.file_get)(i, path.as_mut_ptr(), path.len(), std::ptr::null_mut(), 0)
            };
            let Ok(size) = usize::try_from(size) else {
                break;
            };
            let mut bytes = vec![0; size];
            // SAFETY: at most `bytes.len()` bytes are written.
            unsafe {
                (self.api.file_get)(
                    i,
                    path.as_mut_ptr(),
                    path.len(),
                    bytes.as_mut_ptr(),
                    bytes.len(),
                )
            };
            // SAFETY: the path ends in a zero byte.
            let name = unsafe { CStr::from_ptr(path.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            files.insert(name, bytes);
        }
        files
    }

    pub fn public_key(&self) -> [u8; 32] {
        let mut key = [0; 32];
        // SAFETY: exactly 32 bytes are written.
        unsafe { (self.api.pubkey)(key.as_mut_ptr()) };
        key
    }

    pub fn set_time(&mut self, unix_seconds: u32) {
        // SAFETY: a plain value.
        unsafe { (self.api.set_time)(unix_seconds) }
    }

    pub fn set_battery(&mut self, millivolts: u16) {
        self.battery_mv = Some(millivolts);
        // SAFETY: a plain value.
        unsafe { (self.api.battery)(millivolts) }
    }

    /// Makes the simulated sensors report a value. `kind` is a CayenneLPP type. Types with one value use the
    /// first number. Returns false for an unknown type.
    pub fn set_sensor(&mut self, channel: u8, kind: u8, value: [f64; 3]) -> bool {
        self.sensors.retain(|s| (s.0, s.1) != (channel, kind));
        self.sensors.push((channel, kind, value));
        set_sensor(&self.api, channel, kind, value)
    }

    pub fn queue(&self) -> Queue {
        let (mut free, mut waiting, mut errors) = (0, 0, 0);
        // SAFETY: three valid pointers to distinct locals.
        unsafe { (self.api.queue)(&mut free, &mut waiting, &mut errors) };
        Queue {
            free: free as usize,
            waiting: waiting as usize,
            errors: errors as u32,
        }
    }

    /// Reads a frame with stock's own decoder for frames from the air, `Dispatcher::tryParsePacket`.
    pub fn decode(&self, frame: &[u8]) -> Option<Decoded> {
        let mut out = [0; 8 + 64 + 184];
        // SAFETY: the pointers and lengths describe `frame` and `out`.
        let n =
            unsafe { (self.api.decode)(frame.as_ptr(), frame.len(), out.as_mut_ptr(), out.len()) };
        let out = &out[..usize::try_from(n).ok()?];
        let payload_len = usize::from(u16::from_le_bytes([out[6], out[7]]));
        let (path, payload) = out[8..].split_at(out.len() - 8 - payload_len);
        Some(Decoded {
            header: out[0],
            path_len: out[1],
            transport_codes: [out[2], out[3], out[4], out[5]],
            path: path.to_vec(),
            payload: payload.to_vec(),
        })
    }
}

fn set_sensor(api: &NodeApi, channel: u8, kind: u8, v: [f64; 3]) -> bool {
    // SAFETY: plain values.
    unsafe { (api.sensor)(channel.into(), kind.into(), v[0], v[1], v[2]) == 0 }
}

fn start(
    lease: &Lease,
    seed: u64,
    boots: u64,
    files: &Files,
    battery_mv: Option<u16>,
    sensors: &[(u8, u8, [f64; 3])],
) -> Result<NodeApi, Error> {
    let fail = |why: String| Error::Load(lease.file.clone(), why);
    let api = NodeApi::load(&lease.file)?;
    let mut path = [0 as c_char; 256];
    // SAFETY: only a path is written, cut to fit.
    if unsafe { (api.file_get)(0, path.as_mut_ptr(), path.len(), std::ptr::null_mut(), 0) } >= 0 {
        return Err(fail(
            "the copy still holds the state of an earlier node".into(),
        ));
    }
    // SAFETY: a plain value.
    unsafe { (api.seed)(seed.wrapping_add(boots.wrapping_mul(1_000_003))) };
    for (path, bytes) in files {
        let path = CString::new(path.as_str()).map_err(|e| fail(e.to_string()))?;
        // SAFETY: a valid C string, and a pointer and length that describe `bytes`. Both are copied.
        unsafe { (api.file_put)(path.as_ptr(), bytes.as_ptr(), bytes.len()) };
    }
    if let Some(mv) = battery_mv {
        // SAFETY: a plain value.
        unsafe { (api.battery)(mv) };
    }
    for &(channel, kind, value) in sensors {
        set_sensor(&api, channel, kind, value);
    }
    // SAFETY: called once, first of all calls that run stock's code.
    if unsafe { (api.boot)(0) } != 0 {
        return Err(fail("the program asked to reboot while starting".into()));
    }
    Ok(api)
}
