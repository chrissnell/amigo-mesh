// Time on air in microseconds, from the real RadioLib.
#pragma once
#include <stddef.h>
#include <stdint.h>
uint32_t chip_airtime_us(float bw_khz, int sf, int cr, int preamble, size_t len);
