// Print, Stream and String, as far as stock's sources use them.
#pragma once
#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <vector>

#define BIN 2
#define OCT 8
#define DEC 10
#define HEX 16

// Not built on std::string: parts of that live in the system's C++ library, which would allocate and
// free with the system's memory functions instead of the ones in memory.cpp.
class String {
  std::vector<char> text{'\0'};

public:
  String() {}
  String(const char* s) { concat(s); }
  explicit String(int v) {
    char b[16];
    snprintf(b, sizeof b, "%d", v);
    concat(b);
  }
  const char* c_str() const { return text.data(); }
  size_t length() const { return text.size() - 1; }
  bool concat(const char* s) {
    if (s) text.insert(text.end() - 1, s, s + strlen(s));
    return true;
  }
  bool concat(char c) {
    text.insert(text.end() - 1, c);
    return true;
  }
  String& operator+=(const char* s) {
    concat(s);
    return *this;
  }
  bool operator==(const String& o) const { return strcmp(c_str(), o.c_str()) == 0; }
  bool operator<(const String& o) const { return strcmp(c_str(), o.c_str()) < 0; }
};
inline String operator+(String a, const char* b) {
  a.concat(b);
  return a;
}
inline String operator+(String a, const String& b) { return a + b.c_str(); }
inline String operator+(String a, unsigned b) {
  char digits[16];
  snprintf(digits, sizeof digits, "%u", b);
  return a + digits;
}

class __FlashStringHelper;
class Print;
struct Printable {
  virtual size_t printTo(Print&) const = 0;
};

class Print {
  size_t number(unsigned long long v, int base, bool negative) {
    char b[70];
    char* p = b + sizeof b - 1;
    *p = 0;
    do {
      *--p = "0123456789ABCDEF"[v % base];
      v /= base;
    } while (v);
    if (negative) *--p = '-';
    return write(p);
  }

public:
  virtual ~Print() = default;
  virtual size_t write(uint8_t) = 0;
  virtual size_t write(const uint8_t* b, size_t n) {
    size_t done = 0;
    while (done < n && write(b[done])) done++;
    return done;
  }
  size_t write(const char* s) { return s ? write((const uint8_t*)s, strlen(s)) : 0; }
  size_t write(const char* s, size_t n) { return write((const uint8_t*)s, n); }

  size_t print(char c) { return write((uint8_t)c); }
  size_t print(const char* s) { return write(s); }
  size_t print(const String& s) { return write(s.c_str()); }
  size_t print(long long v, int base = DEC) {
    return v < 0 && base == DEC ? number(0ULL - (unsigned long long)v, base, true) : number(v, base, false);
  }
  size_t print(int v, int base = DEC) { return print((long long)v, base); }
  size_t print(long v, int base = DEC) { return print((long long)v, base); }
  size_t print(unsigned long long v, int base = DEC) { return number(v, base, false); }
  size_t print(unsigned long v, int base = DEC) { return number(v, base, false); }
  size_t print(unsigned v, int base = DEC) { return number(v, base, false); }
  size_t print(unsigned char v, int base = DEC) { return number(v, base, false); }
  size_t print(double v, int places = 2) { return printf("%.*f", places, v); }

  size_t println() { return write("\r\n"); }
  template <class T>
  size_t println(T v) {
    size_t n = print(v);
    return n + println();
  }
  template <class T>
  size_t println(T v, int base) {
    size_t n = print(v, base);
    return n + println();
  }

  size_t printf(const char* format, ...) {
    char b[1024];
    va_list args;
    va_start(args, format);
    int n = vsnprintf(b, sizeof b, format, args);
    va_end(args);
    if (n < 0) return 0;
    return write((const uint8_t*)b, (size_t)n < sizeof b ? n : sizeof b - 1);
  }

  virtual void flush() {}
  virtual int availableForWrite() { return 4096; }
};

class Stream : public Print {
public:
  virtual int available() = 0;
  virtual int read() = 0;
  virtual int peek() = 0;
  virtual size_t readBytes(uint8_t* b, size_t n) {
    size_t i = 0;
    while (i < n && available() > 0) b[i++] = (uint8_t)read();
    return i;
  }
  size_t readBytes(char* b, size_t n) { return readBytes((uint8_t*)b, n); }
};
