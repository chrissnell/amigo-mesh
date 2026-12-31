// Takes the place of CommonCLI.cpp in the function library, to reach a function that is private to that file.
#include <helpers/CommonCLI.cpp>
#include <helpers/TxtDataHelpers.h>

#include "functions.h"

#define API extern "C" __attribute__((visibility("default")))

API double sn_fn_parse_number(int kind, const char* text) {
  switch (kind) {
    case SN_FN_STRTOF: return strtof(text, nullptr);
    case SN_FN_ATOF: return (float)atof(text);
    case SN_FN_ATOI: return atoi(text);
    case SN_FN_CLI_ATOI: return _atoi(text);
    case SN_FN_HEX: return StrHelper::fromHex(text);
    default: return NAN;
  }
}
API int sn_fn_format_number(float v, int three_places, char* out, size_t n) {
  return snprintf(out, n, "%s", three_places ? StrHelper::ftoa3(v) : StrHelper::ftoa(v));
}
