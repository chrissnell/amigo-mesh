// Stock's CustomSX1262 over the real RadioLib and a fake SPI bus, with the Heltec V4's settings.
#define SX126X_DIO3_TCXO_VOLTAGE 1.8
#define SX126X_CURRENT_LIMIT 140
#define SX126X_DIO2_AS_RF_SWITCH true
#define SX126X_RX_BOOSTED_GAIN 1
#define SX126X_REGISTER_PATCH 1

#include <Arduino.h>

#include "fake_sx126x.h"
#include "functions.h"
#include "runtime.h"

class SPIClass;
#include <helpers/radiolib/CustomSX1262.h>

#include <memory>

#define API extern "C" __attribute__((visibility("default")))

namespace {
struct Chip {
  FakeSx126x bus;
  Module module{&bus, FakeSx126x::NSS, FakeSx126x::DIO1, FakeSx126x::RESET, FakeSx126x::BUSY};
  CustomSX1262 radio{&module};
};
std::unique_ptr<Chip> active;

int take_log(FakeSx126x& bus, uint8_t* out, size_t n) {
  bus.logging = false;
  if (bus.log.size() > n) return -1;
  std::copy(bus.log.begin(), bus.log.end(), out);
  return (int)bus.log.size();
}
}  // namespace

API void sn_fn_activity_start(uint32_t preamble_ms, uint32_t payload_ms) {
  active.reset(new Chip);
  active->radio.std_init();
  active->radio.setPreambleMillis(preamble_ms);
  active->radio.setMaxPayloadMillis(payload_ms);
}
API int sn_fn_activity(uint32_t now_ms, uint16_t irq_flags, uint16_t* cleared) {
  if (!active) sn_fn_activity_start(66, 3934);  // CustomSX1262's own first values
  sim_millis = now_ms;
  active->bus.irq = irq_flags;
  active->bus.cleared = 0;
  bool receiving = active->radio.isReceiving();
  *cleared = active->bus.cleared;
  return receiving;
}
API int sn_fn_chip_start_log(uint8_t* out, size_t n) {
  std::unique_ptr<Chip> chip(new Chip);
  chip->bus.logging = true;
  if (!chip->radio.std_init()) return -1;
  return take_log(chip->bus, out, n);
}
API int sn_fn_chip_params_log(float freq_mhz, float bw_khz, uint8_t sf, uint8_t cr, uint8_t* out, size_t n) {
  std::unique_ptr<Chip> chip(new Chip);
  if (!chip->radio.std_init()) return -1;
  chip->bus.logging = true;
  // The calls of CustomSX1262Wrapper::setParams.
  if (chip->radio.setFrequency(freq_mhz) || chip->radio.setSpreadingFactor(sf) || chip->radio.setBandwidth(bw_khz) ||
      chip->radio.setCodingRate(cr) || chip->radio.setPreambleLength(sf <= 8 ? 32 : 16)) {
    return -1;
  }
  return take_log(chip->bus, out, n);
}
