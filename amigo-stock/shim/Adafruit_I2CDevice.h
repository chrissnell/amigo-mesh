// An I2C bus with nothing on it.
#pragma once
#include <Arduino.h>
struct TwoWire {};
extern TwoWire Wire;
struct Adafruit_I2CDevice {
  bool write(const uint8_t*, size_t, bool = true, const uint8_t* = nullptr, size_t = 0) { return false; }
  bool read(uint8_t*, size_t, bool = true) { return false; }
};
