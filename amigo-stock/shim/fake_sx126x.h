// The far end of the SPI bus, as RadioLib's SX126x driver sees it: enough of the chip for the driver to
// start, set its parameters, and read and clear interrupt flags. Needs the real RadioLib.
#pragma once
#include <RadioLib.h>
#include <string.h>

#include <vector>

class FakeSx126x : public RadioLibHal {
  enum : uint8_t {
    CLEAR_IRQ_STATUS = 0x02,
    WRITE_REGISTER = 0x0D,
    GET_PACKET_TYPE = 0x11,
    GET_IRQ_STATUS = 0x12,
    READ_REGISTER = 0x1D,
    GET_STATUS = 0xC0,
  };
  static constexpr uint8_t STATUS_STANDBY = 0x22;
  static constexpr uint8_t PACKET_TYPE_LORA = 0x01;
  static constexpr size_t VERSION_REGISTER = 0x0320;

  uint8_t registers[0x1000] = {};

public:
  static constexpr uint32_t NSS = 8, DIO1 = 14, RESET = 12, BUSY = 13;

  uint16_t irq = 0;
  uint16_t cleared = 0;
  unsigned long now = 0;
  bool logging = false;
  std::vector<uint8_t> log;  // each command that changes the chip: length, bytes

  FakeSx126x() : RadioLibHal(0, 1, 0, 1, 2, 3) { memcpy(registers + VERSION_REGISTER, "SX1261 TEST", 11); }

  void pinMode(uint32_t, uint32_t) override {}
  void digitalWrite(uint32_t, uint32_t) override {}
  uint32_t digitalRead(uint32_t) override { return 0; }
  void attachInterrupt(uint32_t, void (*)(void), uint32_t) override {}
  void detachInterrupt(uint32_t) override {}
  void delay(RadioLibTime_t) override {}
  void delayMicroseconds(RadioLibTime_t) override {}
  RadioLibTime_t millis() override { return now; }
  RadioLibTime_t micros() override { return now * 1000; }
  long pulseIn(uint32_t, uint32_t, RadioLibTime_t) override { return 0; }
  void spiBegin() override {}
  void spiBeginTransaction() override {}
  void spiEndTransaction() override {}
  void spiEnd() override {}

  void spiTransfer(uint8_t* out, size_t len, uint8_t* in) override {
    memset(in, STATUS_STANDBY, len);
    if (len == 0) return;
    switch (out[0]) {
      case GET_PACKET_TYPE:
        if (len > 2) in[2] = PACKET_TYPE_LORA;
        break;
      case GET_IRQ_STATUS:
        if (len > 3) {
          in[2] = irq >> 8;
          in[3] = irq & 0xFF;
        }
        break;
      case CLEAR_IRQ_STATUS:
        if (len > 2) {
          uint16_t mask = (uint16_t)(out[1] << 8 | out[2]);
          irq &= ~mask;
          cleared |= mask;
        }
        break;
      case READ_REGISTER:
        for (size_t i = 4; i < len; i++) in[i] = registers[(address(out) + i - 4) % sizeof registers];
        break;
      case WRITE_REGISTER:
        for (size_t i = 3; i < len; i++) registers[(address(out) + i - 3) % sizeof registers] = out[i];
        break;
    }
    // Commands from 0x10 to 0x1E, and GET_STATUS, only read.
    bool reads = (out[0] >= 0x10 && out[0] <= 0x1E) || out[0] == GET_STATUS;
    if (logging && !reads && len < 256) {
      log.push_back((uint8_t)len);
      log.insert(log.end(), out, out + len);
    }
  }

private:
  static size_t address(const uint8_t* out) { return (size_t)out[1] << 8 | out[2]; }
};
