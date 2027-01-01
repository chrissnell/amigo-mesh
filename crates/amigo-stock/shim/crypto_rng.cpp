// The Crypto library's random source, which stock links but does not use for keys or packets.
#include "RNG.h"

#include <string.h>

RNGClass::RNGClass() {}
RNGClass::~RNGClass() {}
void RNGClass::rand(uint8_t* out, size_t n) { memset(out, 7, n); }
RNGClass RNG;
