//! The C interfaces of the built libraries, `shim/stock_node.h` and `shim/functions.h`.

use std::ffi::{CStr, CString, c_char, c_double, c_int, c_void};
use std::path::Path;

use crate::{Error, build};

/// A loaded shared library. Closing it erases all of the node's state.
struct Handle(*mut c_void);

impl Handle {
    fn open(path: &Path) -> Result<Handle, Error> {
        let fail = |why: String| Error::Load(path.to_owned(), why);
        let name =
            CString::new(path.as_os_str().as_encoded_bytes()).map_err(|e| fail(e.to_string()))?;
        // SAFETY: `name` is a valid C string. The library's initialisers only set up its own globals.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            Err(fail(last_error()))
        } else {
            Ok(Handle(handle))
        }
    }

    fn symbol(&self, path: &Path, name: &CStr) -> Result<*mut c_void, Error> {
        // SAFETY: the handle is open, and `name` is a valid C string.
        let symbol = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        if symbol.is_null() {
            Err(Error::Load(path.to_owned(), last_error()))
        } else {
            Ok(symbol)
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if build::sanitized() {
            return;
        }
        // SAFETY: the handle came from dlopen and is closed once. The function pointers taken from it are
        // private to the struct that owns it.
        unsafe { libc::dlclose(self.0) };
    }
}

fn last_error() -> String {
    // SAFETY: dlerror returns null or a C string that stays valid until the next dl call on this thread.
    unsafe {
        let text = libc::dlerror();
        if text.is_null() {
            "unknown error".into()
        } else {
            CStr::from_ptr(text).to_string_lossy().into_owned()
        }
    }
}

macro_rules! interface {
    ($name:ident, $version:expr, $abi:ident; $($field:ident = $symbol:ident($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        pub(crate) struct $name {
            _handle: Handle,
            $(pub $field: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl $name {
            /// Loads the file at `path`. Two loads of one file would share their state, so the caller must
            /// give each copy its own file.
            pub fn load(path: &Path) -> Result<Self, Error> {
                let handle = Handle::open(path)?;
                let name = CString::new(stringify!($abi)).expect("no zero byte in an identifier");
                // SAFETY: every version of the interface has this function with this type.
                let abi: unsafe extern "C" fn() -> c_int = unsafe { std::mem::transmute(handle.symbol(path, &name)?) };
                // SAFETY: it takes nothing and returns a constant.
                let found = unsafe { abi() };
                if found != $version {
                    return Err(Error::Load(path.to_owned(), format!("interface {found}, expected {}", $version)));
                }
                $(
                    let name = CString::new(stringify!($symbol)).expect("no zero byte in an identifier");
                    // SAFETY: the interface version matches, so the types are those in the header.
                    let $field = unsafe {
                        std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(
                            handle.symbol(path, &name)?,
                        )
                    };
                )*
                Ok(Self { _handle: handle, $($field,)* })
            }
        }

        // SAFETY: a loaded copy is only reached through this value, keeps nothing for each thread, and can
        // be used from any one thread at a time. It is not `Sync`, because of the raw handle.
        unsafe impl Send for $name {}
    };
}

interface! { NodeApi, 2, sn_abi;
    seed = sn_seed(u64);
    file_put = sn_file_put(*const c_char, *const u8, usize);
    boot = sn_boot(u64) -> c_int;
    run = sn_loop(u64) -> c_int;
    rx = sn_rx(*const u8, usize, f32, f32, c_int) -> c_int;
    channel = sn_channel(c_int, c_int, f32);
    tx_take = sn_tx_take(*mut u8, usize) -> c_int;
    tx_done = sn_tx_done();
    radio = sn_radio(*mut f32, *mut f32, *mut c_int, *mut c_int, *mut c_int, *mut c_int);
    airtime_us = sn_airtime_us(usize) -> u32;
    radio_fault = sn_radio_fault(c_int);
    serial_in = sn_serial_in(*const u8, usize);
    serial_out = sn_serial_out(*mut u8, usize) -> usize;
    file_get = sn_file_get(usize, *mut c_char, usize, *mut u8, usize) -> c_int;
    pubkey = sn_pubkey(*mut u8);
    set_time = sn_set_time(u32);
    battery = sn_battery(u16);
    sensor = sn_sensor(c_int, c_int, c_double, c_double, c_double) -> c_int;
    queue = sn_queue(*mut c_int, *mut c_int, *mut c_int);
    decode = sn_decode(*const u8, usize, *mut u8, usize) -> c_int;
}

/// `sn_fn_packet_spec`
#[repr(C)]
pub(crate) struct RawPacketSpec {
    pub kind: u8,
    pub route: u8,
    pub hash_size: u8,
    pub path_len: u8,
    pub returned_path_len: u8,
    pub extra_type: u8,
    pub remaining: u8,
    pub flags: u8,
    pub random: u8,
    pub time: u32,
    pub tag: u32,
    pub auth: u32,
    pub sender_prv: *const u8,
    pub peer_pub: *const u8,
    pub channel: *const u8,
    pub region_key: *const u8,
    pub path: *const u8,
    pub returned_path: *const u8,
    pub plain: *const u8,
    pub plain_n: usize,
}

/// `sn_fn_client`
#[repr(C)]
#[derive(Default)]
pub(crate) struct RawClient {
    pub key: [u8; 32],
    pub permissions: u8,
    pub shared_login: u8,
    pub last_activity: u32,
}

interface! { FunctionApi, 2, sn_fn_abi;
    sha256 = sn_fn_sha256(*const u8, usize, *const u8, usize, *mut u8, usize);
    packet_hash = sn_fn_packet_hash(u8, u8, *const u8, usize, *mut u8);
    seal = sn_fn_seal(*const u8, *const u8, usize, *mut u8) -> c_int;
    open = sn_fn_open(*const u8, *const u8, usize, *mut u8) -> c_int;
    keypair = sn_fn_keypair(*const u8, *mut u8, *mut u8);
    public_key = sn_fn_public_key(*const u8, *mut u8);
    key_valid = sn_fn_key_valid(*const u8) -> c_int;
    shared_secret = sn_fn_shared_secret(*const u8, *const u8, *mut u8);
    sign = sn_fn_sign(*const u8, *const u8, usize, *mut u8);
    verify = sn_fn_verify(*const u8, *const u8, usize, *const u8) -> c_int;
    channel_hash = sn_fn_channel_hash(*const u8, *mut u8) -> c_int;
    text_expected_ack = sn_fn_text_expected_ack(*const u8, *const u8, u32, u8, *const c_char, *mut u8) -> c_int;
    text_ack = sn_fn_text_ack(*const u8, *const u8, *const u8, usize, *mut u8) -> c_int;
    packet = sn_fn_packet(*const RawPacketSpec, *mut u8, usize) -> c_int;
    region_key = sn_fn_region_key(*const c_char, *mut u8);
    transport_code = sn_fn_transport_code(*const u8, u8, *const u8, usize) -> u16;
    region_reset = sn_fn_region_reset();
    region_put = sn_fn_region_put(*const c_char, u16, u16) -> c_int;
    region_set_flags = sn_fn_region_set_flags(u16, u8) -> c_int;
    region_set_home = sn_fn_region_set_home(u16) -> c_int;
    region_set_default = sn_fn_region_set_default(u16) -> c_int;
    region_home = sn_fn_region_home() -> c_int;
    region_default = sn_fn_region_default() -> c_int;
    region_remove = sn_fn_region_remove(u16) -> c_int;
    region_find = sn_fn_region_find(*const c_char) -> c_int;
    region_find_prefix = sn_fn_region_find_prefix(*const c_char) -> c_int;
    region_match = sn_fn_region_match(u16, u8, *const u8, usize, u8) -> c_int;
    region_export = sn_fn_region_export(*mut c_char, usize) -> c_int;
    region_names = sn_fn_region_names(*mut c_char, usize, u8, c_int) -> c_int;
    hop_limit_exceeded = sn_fn_hop_limit_exceeded(u8, u8, u16, u8, u8, u8) -> c_int;
    reply_route = sn_fn_reply_route(c_int, c_int, c_int) -> c_int;
    reply_scope = sn_fn_reply_scope(c_int, c_int, c_int) -> c_int;
    clients_reset = sn_fn_clients_reset();
    client_put = sn_fn_client_put(*const u8, u8, c_int) -> c_int;
    client_set_activity = sn_fn_client_set_activity(*const u8, u32) -> c_int;
    client_set_permissions = sn_fn_client_set_permissions(*const u8, usize, u8) -> c_int;
    client_get = sn_fn_client_get(c_int, *mut RawClient) -> c_int;
    set_radio = sn_fn_set_radio(f32, u8, u8);
    packet_score = sn_fn_packet_score(f32, c_int) -> f32;
    rx_delay = sn_fn_rx_delay(f32, f32, u32) -> c_int;
    relay_delay_max = sn_fn_relay_delay_max(c_int, f32, u8, usize) -> u32;
    packet_limits = sn_fn_packet_limits(f32, u8, u8, *mut u32, *mut u32);
    time_on_air = sn_fn_time_on_air(f32, u8, u8, c_int, usize) -> u32;
    noise_reset = sn_fn_noise_reset();
    noise_sample = sn_fn_noise_sample(f32, c_int) -> c_int;
    activity_start = sn_fn_activity_start(u32, u32);
    activity = sn_fn_activity(u32, u16, *mut u16) -> c_int;
    chip_start_log = sn_fn_chip_start_log(*mut u8, usize) -> c_int;
    chip_params_log = sn_fn_chip_params_log(f32, f32, u8, u8, *mut u8, usize) -> c_int;
    telemetry = sn_fn_telemetry(u8, u8, *const c_double, *mut u8, usize) -> c_int;
    parse_number = sn_fn_parse_number(c_int, *const c_char) -> c_double;
    format_number = sn_fn_format_number(f32, c_int, *mut c_char, usize) -> c_int;
}
