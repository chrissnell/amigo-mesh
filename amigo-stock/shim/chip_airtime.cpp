#include "chip_airtime.h"

#include "fake_sx126x.h"

uint32_t chip_airtime_us(float bw_khz, int sf, int cr, int preamble, size_t len) {
  static FakeSx126x bus;
  static Module module(&bus, FakeSx126x::NSS, FakeSx126x::DIO1, FakeSx126x::RESET, FakeSx126x::BUSY);
  static SX1262 chip(&module);
  static bool started = false;
  static float now_bw = 0;
  static int now_sf = 0, now_cr = 0, now_preamble = 0;

  if (!started) {
    if (chip.begin(869.618, 62.5, 8, 5, RADIOLIB_SX126X_SYNC_WORD_PRIVATE, 10, 16, 1.8, false) != RADIOLIB_ERR_NONE) return 0;
    if (chip.setCRC(1) != RADIOLIB_ERR_NONE) return 0;
    started = true;
  }
  if (sf != now_sf || bw_khz != now_bw || cr != now_cr || preamble != now_preamble) {
    // The order stock sets them in. A value the driver refuses leaves the old one in use, as on a board.
    chip.setSpreadingFactor(sf);
    chip.setBandwidth(bw_khz);
    chip.setCodingRate(cr);
    chip.setPreambleLength(preamble);
    now_sf = sf;
    now_bw = bw_khz;
    now_cr = cr;
    now_preamble = preamble;
  }
  return (uint32_t)chip.getTimeOnAir(len);
}
