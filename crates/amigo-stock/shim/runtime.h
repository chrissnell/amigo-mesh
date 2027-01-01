// What the host controls in every library built from the shim.
#pragma once
#include <stdint.h>

#include <deque>

extern unsigned long sim_millis;
extern uint64_t sim_seed;
extern std::deque<uint8_t> serial_in, serial_out;
