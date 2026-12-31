// With ESP32 defined, the Crypto library would pick the ESP32's AES hardware. Use its portable code.
#pragma once
#pragma push_macro("ESP32")
#undef ESP32
#include_next <AES.h>
#pragma pop_macro("ESP32")
