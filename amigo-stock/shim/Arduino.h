// The part of the Arduino interface that stock's sources use, for a computer.
#pragma once
#include <algorithm>
#include <math.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>

#include <type_traits>

#include "Stream.h"

using std::abs;  // for every type of number, not only int
using std::isinf;
using std::isnan;

typedef uint8_t byte;
typedef bool boolean;

// Time comes from the host and is 64 bits wide, so it never wraps here.
unsigned long millis();
unsigned long micros();
void delay(unsigned long ms);
inline void delayMicroseconds(unsigned) {}
inline void yield() {}

// Numbers come from the seed given by the host.
long random(long max);
long random(long min, long max);
void randomSeed(unsigned long seed);

inline char* ltoa(long v, char* out, int base) {
  sprintf(out, base == 16 ? "%lx" : "%ld", v);
  return out;
}
inline char* ultoa(unsigned long v, char* out, int base) {
  sprintf(out, base == 16 ? "%lx" : "%lu", v);
  return out;
}
inline char* itoa(int v, char* out, int base) { return ltoa(v, out, base); }

#define LOW 0
#define HIGH 1
#define INPUT 0
#define OUTPUT 1
#define INPUT_PULLUP 2
inline void pinMode(int, int) {}
inline void digitalWrite(int, int) {}
inline int digitalRead(int) { return HIGH; }

#define PI 3.14159265358979323846
#define constrain(v, lo, hi) ((v) < (lo) ? (lo) : ((v) > (hi) ? (hi) : (v)))
template <class A, class B>
constexpr std::common_type_t<A, B> min(A a, B b) {
  return b < a ? b : a;
}
template <class A, class B>
constexpr std::common_type_t<A, B> max(A a, B b) {
  return a < b ? b : a;
}

// Constants live in ordinary memory.
#define PROGMEM
#define F(text) (text)
#define memcpy_P memcpy
#define strlen_P strlen
#define pgm_read_byte(p) (*(const uint8_t*)(p))
#define pgm_read_word(p) (*(const uint16_t*)(p))
#define pgm_read_dword(p) (*(const uint32_t*)(p))
#define ICACHE_RAM_ATTR
#define IRAM_ATTR

class HardwareSerial : public Stream {
public:
  using Print::write;
  HardwareSerial(int = 0) {}
  void begin(long, int = 0, int = 0, int = 0) {}
  void end() {}
  void setPins(int, int) {}
  size_t write(uint8_t c) override;
  int available() override;
  int read() override;
  int peek() override;
  operator bool() const { return true; }
};
extern HardwareSerial Serial;
