//! The chip's commands as bytes. Numbers in brackets are tables of the data sheet.
//!
//! Commands that read have room for the answer after the opcode and its parameters.
//! The chip replaces every byte but the first.

use crate::TcxoVoltage;
use crate::regs::{PaSetting, SYNC_WORD, reg};

/// Before going to sleep (13-1). Warm sleep keeps the settings, cold sleep loses them.
pub const fn set_sleep(warm: bool) -> [u8; 2] {
    [0x84, if warm { 0x04 } else { 0x00 }]
}

/// Wakes the chip. RadioLib: `SX126x_commands.cpp:79-84`.
pub const NOP: [u8; 1] = [0x00];

/// Standby on the internal oscillator (13-3).
pub const fn set_standby_rc() -> [u8; 2] {
    [0x80, 0x00]
}

/// Sends the frame in the buffer, with no time limit of the chip's own (13-6).
pub const fn set_tx() -> [u8; 4] {
    [0x83, 0x00, 0x00, 0x00]
}

/// Receives one packet after another until told otherwise (13-8).
pub const fn set_rx_continuous() -> [u8; 4] {
    [0x82, 0xFF, 0xFF, 0xFF]
}

/// Starts a channel scan (13-13).
pub const fn set_cad() -> [u8; 1] {
    [0xC5]
}

/// Which regulator to use (13-16).
pub const fn set_regulator(dc_dc: bool) -> [u8; 2] {
    [0x96, if dc_dc { 0x01 } else { 0x00 }]
}

/// Every calibration (13-17). It puts the image calibration back to 902-928 MHz.
pub const fn calibrate_all() -> [u8; 2] {
    [0x89, 0x7F]
}

/// Calibrates image rejection for a band (13-19).
pub const fn calibrate_image([low, high]: [u8; 2]) -> [u8; 3] {
    [0x98, low, high]
}

/// The amplifier of an SX1262 (13-20).
pub const fn set_pa_config(pa: PaSetting) -> [u8; 5] {
    [0x95, pa.duty, pa.hp_max, 0x00, 0x01]
}

/// Power, with a ramp of 200 µs (13-40).
pub const fn set_tx_params(pa: PaSetting) -> [u8; 3] {
    [0x8E, pa.power.cast_unsigned(), 0x04]
}

/// Standby on the internal oscillator after a frame (13-22).
pub const fn set_fallback_standby_rc() -> [u8; 2] {
    [0x93, 0x20]
}

/// Writes one register (13-24).
pub const fn write_register(address: u16, value: u8) -> [u8; 4] {
    let [high, low] = address.to_be_bytes();
    [0x0D, high, low, value]
}

/// Both bytes of the sync word.
pub const fn write_sync_word() -> [u8; 5] {
    let [high, low] = reg::SYNC_WORD_HIGH.to_be_bytes();
    [0x0D, high, low, SYNC_WORD[0], SYNC_WORD[1]]
}

/// Keeps the receive gain through warm sleep.
pub const fn write_retention() -> [u8; 6] {
    let [high, low] = reg::RETENTION.to_be_bytes();
    let [gain_high, gain_low] = reg::RX_GAIN.to_be_bytes();
    [0x0D, high, low, 1, gain_high, gain_low]
}

/// Reads one register, into the last byte (13-25).
pub const fn read_register(address: u16) -> [u8; 5] {
    let [high, low] = address.to_be_bytes();
    [0x1D, high, low, 0, 0]
}

/// Reads the chip's name, into the last 6 bytes.
pub const fn read_version() -> [u8; 10] {
    let [high, low] = reg::VERSION.to_be_bytes();
    [0x1D, high, low, 0, 0, 0, 0, 0, 0, 0]
}

/// Reads the sync word, into the last 2 bytes.
pub const fn read_sync_word() -> [u8; 6] {
    let [high, low] = reg::SYNC_WORD_HIGH.to_be_bytes();
    [0x1D, high, low, 0, 0, 0]
}

/// Goes before the bytes of a frame, for the start of the buffer (13-26).
pub const WRITE_BUFFER: [u8; 2] = [0x0E, 0x00];

/// Goes before reading from the buffer (13-27).
pub const fn read_buffer(offset: u8) -> [u8; 3] {
    [0x1E, offset, 0]
}

/// Which flags to record, and which of them raise DIO1 (13-28).
pub const fn set_dio_irq(record: u16, dio1: u16) -> [u8; 9] {
    let [r1, r0] = record.to_be_bytes();
    let [d1, d0] = dio1.to_be_bytes();
    [0x08, r1, r0, d1, d0, 0, 0, 0, 0]
}

/// Reads the flags, into the last 2 bytes (13-30).
pub const fn get_irq_status() -> [u8; 4] {
    [0x12, 0, 0, 0]
}

/// Clears flags (13-31).
pub const fn clear_irq(flags: u16) -> [u8; 3] {
    let [high, low] = flags.to_be_bytes();
    [0x02, high, low]
}

/// Lets DIO2 drive the antenna switch (13-32).
pub const fn set_dio2_rf_switch() -> [u8; 2] {
    [0x9D, 0x01]
}

/// Supplies the oscillator from DIO3, and waits 5 ms for it each time (13-34).
/// RadioLib: `SX126x.h:541`.
pub const fn set_tcxo(voltage: TcxoVoltage) -> [u8; 5] {
    // 320 steps of 15.625 µs.
    [0x97, voltage as u8, 0x00, 0x01, 0x40]
}

/// The carrier (13-36).
pub const fn set_frequency(word: u32) -> [u8; 5] {
    let [a, b, c, d] = word.to_be_bytes();
    [0x86, a, b, c, d]
}

/// LoRa (13-37). It must come before the modulation.
pub const fn set_packet_type_lora() -> [u8; 2] {
    [0x8A, 0x01]
}

/// Spreading factor, bandwidth code, coding rate from 5 to 8, low data rate (13-42).
pub const fn set_modulation(sf: u8, bandwidth: u8, cr: u8, low_data_rate: bool) -> [u8; 5] {
    [
        0x8B,
        sf,
        bandwidth,
        cr.saturating_sub(4),
        low_data_rate as u8,
    ]
}

/// Explicit header, checksum on, standard IQ (13-51, 13-66).
pub const fn set_packet_params(preamble: u16, len: u8) -> [u8; 7] {
    let [high, low] = preamble.to_be_bytes();
    [0x8C, high, low, 0x00, len, 0x01, 0x00]
}

/// A scan of 4 symbols, then standby. RadioLib: `SX126x_commands.cpp:104-141`.
pub const fn set_cad_params(sf: u8) -> [u8; 8] {
    [0x88, 0x02, sf.saturating_add(13), 10, 0x00, 0, 0, 0]
}

/// Frames to send, and received ones, both start at offset 0 (13-74).
pub const fn set_buffer_base() -> [u8; 3] {
    [0x8F, 0x00, 0x00]
}

/// Reads the status, into the last byte (13-77).
pub const fn get_status() -> [u8; 2] {
    [0xC0, 0]
}

/// Reads the signal strength now, into the last byte (13-81).
pub const fn get_rssi() -> [u8; 3] {
    [0x15, 0, 0]
}

/// Reads length and start of the last packet, into the last 2 bytes (13-78).
pub const fn get_rx_buffer_status() -> [u8; 4] {
    [0x13, 0, 0, 0]
}

/// Reads average signal strength, signal-to-noise ratio and signal strength of the last
/// packet, into the last 3 bytes (13-79).
pub const fn get_packet_status() -> [u8; 5] {
    [0x14, 0, 0, 0, 0]
}

/// Reads the chip's faults, into the last 2 bytes (13-84).
pub const fn get_device_errors() -> [u8; 4] {
    [0x17, 0, 0, 0]
}

/// Clears the chip's faults (13-86).
pub const fn clear_device_errors() -> [u8; 3] {
    [0x07, 0x00, 0x00]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regs::{irq, pa_setting};

    /// Bytes from the data sheet and from RadioLib, written out.
    #[test]
    fn bytes_of_each_command() {
        assert_eq!(set_sleep(true), [0x84, 0x04]);
        assert_eq!(set_sleep(false), [0x84, 0x00]);
        assert_eq!(set_regulator(true), [0x96, 0x01]);
        assert_eq!(set_tcxo(TcxoVoltage::V1_8), [0x97, 0x02, 0x00, 0x01, 0x40]);
        assert_eq!(set_modulation(8, 3, 5, false), [0x8B, 0x08, 0x03, 0x01, 0]);
        assert_eq!(set_packet_params(32, 255), [0x8C, 0, 0x20, 0, 0xFF, 1, 0]);
        assert_eq!(set_frequency(0x3659_E340), [0x86, 0x36, 0x59, 0xE3, 0x40]);
        assert_eq!(set_pa_config(pa_setting(10)), [0x95, 1, 2, 0, 1]);
        assert_eq!(set_tx_params(pa_setting(10)), [0x8E, 0x16, 0x04]);
        assert_eq!(set_tx_params(pa_setting(-9)), [0x8E, 0xFB, 0x04]);
        assert_eq!(set_cad_params(9), [0x88, 0x02, 0x16, 0x0A, 0, 0, 0, 0]);
        assert_eq!(write_sync_word(), [0x0D, 0x07, 0x40, 0x14, 0x24]);
        assert_eq!(write_retention(), [0x0D, 0x02, 0x9F, 0x01, 0x08, 0xAC]);
        assert_eq!(
            set_dio_irq(irq::RECEIVE, irq::RX_DONE),
            [0x08, 0x02, 0x76, 0x00, 0x02, 0, 0, 0, 0]
        );
        assert_eq!(
            set_dio_irq(irq::TRANSMIT, irq::TX_DONE),
            [0x08, 0x02, 0x01, 0x00, 0x01, 0, 0, 0, 0]
        );
        assert_eq!(clear_irq(irq::ALL), [0x02, 0x43, 0xFF]);
    }
}
