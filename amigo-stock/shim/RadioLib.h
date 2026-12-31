// A radio chip for stock's own RadioLibWrappers.cpp to drive. Its events come from the host.
#pragma once
#include <Arduino.h>

#include "chip_airtime.h"
#include "stock_node.h"

#define RADIOLIB_ERR_NONE 0
#define RADIOLIB_ERR_TX_TIMEOUT (-5)
#define RADIOLIB_ERR_RX_TIMEOUT (-6)
#define RADIOLIB_ERR_CRC_MISMATCH (-7)
#define RADIOLIB_CHANNEL_FREE (-15)
#define RADIOLIB_ERR_LORA_HEADER_DAMAGED (-24)
#define RADIOLIB_LORA_DETECTED (-702)

class SimChip {
public:
  // Settings.
  float freq = 0, bw = 62.5;
  int sf = 8, cr = 5, preamble = 16, power = 0;
  // What the host says is on the air now.
  bool receiving = false, busy = false;
  float rssi_now = -120;
  // The last frame received, and the frame to send.
  uint8_t rx[256] = {}, tx[256] = {};
  int rx_len = 0, tx_len = 0;
  bool rx_ok = true, listening = false, tx_waiting = false;
  float rx_snr = 0, rx_rssi = -120;
  int fault = SN_RADIO_OK;
  void (*on_event)() = nullptr;

  void setPacketReceivedAction(void (*f)()) { on_event = f; }
  int setPreambleLength(int n) {
    preamble = n;
    return RADIOLIB_ERR_NONE;
  }
  int setOutputPower(int dbm) {
    power = dbm;
    return RADIOLIB_ERR_NONE;
  }
  int standby() {
    listening = false;
    return RADIOLIB_ERR_NONE;
  }
  int sleep() { return standby(); }
  int startReceive() {
    if (fault == SN_RADIO_RX_DEAD) {
      listening = false;
      return RADIOLIB_ERR_RX_TIMEOUT;
    }
    listening = true;
    return RADIOLIB_ERR_NONE;
  }
  size_t getPacketLength() { return rx_len; }
  int readData(uint8_t* out, size_t n) {
    memcpy(out, rx, n);
    rx_len = 0;
    return rx_ok ? RADIOLIB_ERR_NONE : RADIOLIB_ERR_CRC_MISMATCH;
  }
  int startTransmit(uint8_t* frame, size_t n) {
    listening = false;
    if (fault == SN_RADIO_TX_REFUSED) return RADIOLIB_ERR_TX_TIMEOUT;
    memcpy(tx, frame, n);
    tx_len = n;
    tx_waiting = true;
    return RADIOLIB_ERR_NONE;
  }
  int finishTransmit() { return RADIOLIB_ERR_NONE; }
  int scanChannel() { return busy ? RADIOLIB_LORA_DETECTED : RADIOLIB_CHANNEL_FREE; }
  float getRSSI() const { return rx_rssi; }
  float getSNR() const { return rx_snr; }
  uint32_t getTimeOnAir(size_t n) { return chip_airtime_us(bw, sf, cr, preamble, n); }
  int32_t random(int32_t max) { return (int32_t)::random((long)max); }
  uint8_t randomByte() { return (uint8_t)::random(256L); }
};

// An alias, because the real RadioLib is linked in as well and has a class of this name.
using PhysicalLayer = SimChip;
