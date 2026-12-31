#include "stock_node.h"

#include <Mesh.h>
#include <SPIFFS.h>
#include <target.h>

#include "runtime.h"

#define API extern "C" __attribute__((visibility("default")))

void setup();
void loop();
mesh::Mesh& sim_mesh();

namespace {
// Names protected members of the dispatcher, so that a node's own can be read.
struct Reach : mesh::Mesh {
  static mesh::PacketManager* packets(mesh::Mesh& m) { return m.*(&Reach::_mgr); }
  static int errors(mesh::Mesh& m) { return m.*(&Reach::_err_flags); }
};
}  // namespace

API int sn_abi() { return SN_ABI; }
API void sn_seed(uint64_t seed) { sim_seed = seed; }

API void sn_file_put(const char* path, const uint8_t* data, size_t n) {
  SPIFFS.files[path] = std::make_shared<std::vector<uint8_t>>(data, data + n);
}
API int sn_file_get(size_t i, char* path, size_t path_n, uint8_t* out, size_t n) {
  if (i >= SPIFFS.files.size()) return -1;
  auto file = std::next(SPIFFS.files.begin(), i);
  const auto& bytes = *file->second;
  snprintf(path, path_n, "%s", file->first.c_str());
  if (!bytes.empty() && n) memcpy(out, bytes.data(), std::min(bytes.size(), n));
  return (int)bytes.size();
}

API int sn_boot(uint64_t ms) {
  sim_millis = ms;
  try {
    setup();
  } catch (Rebooted&) {
    return 1;
  }
  return 0;
}
API int sn_loop(uint64_t ms) {
  sim_millis = ms;
  try {
    loop();
  } catch (Rebooted&) {
    return 1;
  }
  return 0;
}

API int sn_rx(const uint8_t* data, size_t n, float snr, float rssi, int crc_ok) {
  if (!chip.listening || n > 255) return 0;
  memset(chip.rx, 0, sizeof chip.rx);
  memcpy(chip.rx, data, n);
  chip.rx_len = (int)n;
  chip.rx_snr = snr;
  chip.rx_rssi = rssi;
  chip.rx_ok = crc_ok;
  if (chip.on_event) chip.on_event();
  return 1;
}
API void sn_channel(int receiving, int cad_busy, float rssi) {
  chip.receiving = receiving;
  chip.busy = cad_busy;
  chip.rssi_now = rssi;
}
API int sn_tx_take(uint8_t* out, size_t n) {
  if (!chip.tx_waiting || (size_t)chip.tx_len > n) return 0;
  chip.tx_waiting = false;
  memcpy(out, chip.tx, chip.tx_len);
  return chip.tx_len;
}
API void sn_tx_done() {
  if (chip.fault != SN_RADIO_TX_STUCK && chip.on_event) chip.on_event();
}
API void sn_radio(float* freq, float* bw, int* sf, int* cr, int* preamble, int* power) {
  *freq = chip.freq;
  *bw = chip.bw;
  *sf = chip.sf;
  *cr = chip.cr;
  *preamble = chip.preamble;
  *power = chip.power;
}
API uint32_t sn_airtime_us(size_t n) { return chip.getTimeOnAir(n); }
API void sn_radio_fault(int kind) { chip.fault = kind; }

API void sn_serial_in(const uint8_t* data, size_t n) { serial_in.insert(serial_in.end(), data, data + n); }
API size_t sn_serial_out(uint8_t* out, size_t n) {
  size_t count = std::min(n, serial_out.size());
  std::copy_n(serial_out.begin(), count, out);
  serial_out.erase(serial_out.begin(), serial_out.begin() + count);
  return count;
}

API void sn_pubkey(uint8_t out[32]) { memcpy(out, sim_mesh().self_id.pub_key, 32); }
API void sn_set_time(uint32_t epoch) { rtc_clock.setCurrentTime(epoch); }
API void sn_battery(uint16_t millivolts) { board.battery_mv = millivolts; }
API int sn_sensor(int channel, int type, double a, double b, double c) {
  SimSensors::Reading reading{(uint8_t)channel, (uint8_t)type, {a, b, c}};
  CayenneLPP trial(16);
  if (!lpp_add(trial, reading.channel, reading.type, reading.value)) return -1;
  for (auto& r : sensors.readings) {
    if (r.channel == reading.channel && r.type == reading.type) {
      r = reading;
      return 0;
    }
  }
  sensors.readings.push_back(reading);
  return 0;
}
API void sn_queue(int* free_packets, int* waiting, int* error_flags) {
  auto* packets = Reach::packets(sim_mesh());
  *free_packets = packets->getFreeCount();
  *waiting = packets->getOutboundTotal();
  *error_flags = Reach::errors(sim_mesh());
}

API int sn_decode(const uint8_t* data, size_t n, uint8_t* out, size_t out_n) {
  // A full-size, cleared buffer, as in stock's own receive path.
  uint8_t raw[256] = {};
  if (n == 0 || n > 255) return -1;
  memcpy(raw, data, n);
  mesh::Packet p;
  if (!sim_mesh().tryParsePacket(&p, raw, (int)n)) return -1;
  size_t path_n = p.getPathByteLen();
  size_t total = 8 + path_n + p.payload_len;
  if (total > out_n) return -2;
  out[0] = p.header;
  out[1] = (uint8_t)p.path_len;
  memcpy(out + 2, p.transport_codes, 4);
  out[6] = p.payload_len & 0xFF;
  out[7] = p.payload_len >> 8;
  memcpy(out + 8, p.path, path_n);
  memcpy(out + 8 + path_n, p.payload, p.payload_len);
  return (int)total;
}
