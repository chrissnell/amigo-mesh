#include "runtime.h"

#include <Arduino.h>
#include <Mesh.h>
#include <SPIFFS.h>
#include <Wire.h>
#include <target.h>

unsigned long sim_millis = 0;
uint64_t sim_seed = 1;
std::deque<uint8_t> serial_in, serial_out;

static const size_t SERIAL_OUT_LIMIT = 65536;

// SplitMix64: any seed gives a good sequence, and the state is one number.
static uint32_t next_random() {
  sim_seed += 0x9E3779B97F4A7C15ULL;
  uint64_t z = sim_seed;
  z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ULL;
  z = (z ^ (z >> 27)) * 0x94D049BB133111EBULL;
  return (uint32_t)((z ^ (z >> 31)) >> 32);
}

unsigned long millis() { return sim_millis; }
unsigned long micros() { return sim_millis * 1000; }
void delay(unsigned long) {}
void randomSeed(unsigned long) {}  // the host's seed stays in charge
long random(long max) { return max > 0 ? (long)(next_random() % (uint32_t)max) : 0; }
long random(long min, long max) { return min >= max ? min : min + random(max - min); }

size_t HardwareSerial::write(uint8_t c) {
  serial_out.push_back(c);
  if (serial_out.size() > SERIAL_OUT_LIMIT) serial_out.pop_front();
  return 1;
}
int HardwareSerial::available() { return (int)serial_in.size(); }
int HardwareSerial::peek() { return serial_in.empty() ? -1 : serial_in.front(); }
int HardwareSerial::read() {
  int c = peek();
  if (c >= 0) serial_in.pop_front();
  return c;
}

HardwareSerial Serial;
fs::SPIFFSFS SPIFFS;
TwoWire Wire;
SimChip chip;
SimBoard board;
SimRadio radio_driver(chip, board);
VolatileRTCClock rtc_clock;
SimSensors sensors;

bool radio_init() {
  radio_driver.setParams(LORA_FREQ, LORA_BW, LORA_SF, 5);
  return true;
}
mesh::LocalIdentity radio_new_identity() {
  RadioNoiseListener noise(chip);
  return mesh::LocalIdentity(&noise);
}
