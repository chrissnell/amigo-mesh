// The "board" that stock's programs are built for.
#pragma once
#include <RadioLib.h>
#include <helpers/ArduinoHelpers.h>
#include <helpers/KeyValueStore.h>
#include <helpers/SensorManager.h>
#include <helpers/radiolib/RadioLibWrappers.h>

#include <vector>

#include "lpp_add.h"

// Thrown by reboot(), which never returns on a board. Caught in stock_node.cpp.
struct Rebooted {};

struct SimBoard : mesh::MainBoard {
  uint16_t battery_mv = 4000;
  void begin() {}
  void attachDynamicPrefs(KeyValueStore*) {}
  void setInhibitSleep(bool) {}
  uint16_t getBattMilliVolts() override { return battery_mv; }
  const char* getManufacturerName() const override { return "Simulated"; }
  uint8_t getStartupReason() const override { return BD_STARTUP_NORMAL; }
  void reboot() override { throw Rebooted(); }
};

struct SimRadio : RadioLibWrapper {
  SimChip& chip;
  bool boosted = true;
  SimRadio(SimChip& c, mesh::MainBoard& b) : RadioLibWrapper(c, b), chip(c) {}

  void setParams(float freq, float bw, uint8_t sf, uint8_t cr) override {
    chip.freq = freq;
    chip.bw = bw;
    chip.sf = sf;
    chip.cr = cr;
    updatePreamble(sf);
  }
  bool isReceivingPacket() override { return chip.receiving; }
  float getCurrentRSSI() override { return chip.rssi_now; }
  uint8_t getSpreadingFactor() const { return chip.sf; }
  float packetScore(float snr, int len) override { return packetScoreInt(snr, chip.sf, len); }
  bool supportsRxBoostedGain() const { return true; }
  bool setRxBoostedGainMode(bool on) override {
    boosted = on;
    return true;
  }
  bool getRxBoostedGainMode() const { return boosted; }
};

struct SimSensors : SensorManager {
  struct Reading {
    uint8_t channel, type;
    double value[3];
  };
  std::vector<Reading> readings;

  bool begin() override { return true; }
  bool querySensors(uint8_t allowed, CayenneLPP& out) override {
    for (auto& r : readings) {
      uint8_t needs = r.type == LPP_GPS ? TELEM_PERM_LOCATION : TELEM_PERM_ENVIRONMENT;
      if (allowed & needs) lpp_add(out, r.channel, r.type, r.value);
    }
    return true;
  }
};

extern SimChip chip;
extern SimBoard board;
extern SimRadio radio_driver;
extern VolatileRTCClock rtc_clock;
extern SimSensors sensors;
bool radio_init();
mesh::LocalIdentity radio_new_identity();
