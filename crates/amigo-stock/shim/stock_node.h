/* One loaded copy of the library is one node. All calls come from one thread at a time.
 * `ms` is the time since this node booted. */
#pragma once
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Raise it with every change to this file. */
#define SN_ABI 2

enum {
  SN_RADIO_OK = 0,
  SN_RADIO_TX_REFUSED = 1, /* a send fails to start */
  SN_RADIO_TX_STUCK = 2,   /* a send starts, but its end is never reported */
  SN_RADIO_RX_DEAD = 3,    /* once receiving stops, it cannot be started again */
};

int sn_abi(void);

/* Before sn_boot: randomness and flash contents. */
void sn_seed(uint64_t seed);
void sn_file_put(const char* path, const uint8_t* data, size_t n);

/* setup() and loop(). 1 means the program asked to reboot: unload this copy. */
int sn_boot(uint64_t ms);
int sn_loop(uint64_t ms);

/* A frame ended at this node. Returns 0 if the radio was not receiving. */
int sn_rx(const uint8_t* data, size_t n, float snr, float rssi, int crc_ok);
/* What the chip would report now: a packet arriving, a channel scan, signal strength. */
void sn_channel(int receiving, int cad_busy, float rssi);
/* A frame to send: its length, or 0. Then sn_tx_done when its time on air is over. */
int sn_tx_take(uint8_t* out, size_t n);
void sn_tx_done(void);
void sn_radio(float* freq, float* bw, int* sf, int* cr, int* preamble, int* power);
uint32_t sn_airtime_us(size_t n);
/* One of SN_RADIO_..., in force until changed. */
void sn_radio_fault(int kind);

/* The USB port. */
void sn_serial_in(const uint8_t* data, size_t n);
size_t sn_serial_out(uint8_t* out, size_t n);

/* File number i. Returns its size, or -1 past the end. */
int sn_file_get(size_t i, char* path, size_t path_n, uint8_t* out, size_t n);
void sn_pubkey(uint8_t out[32]);
void sn_set_time(uint32_t epoch);
void sn_battery(uint16_t millivolts);
/* A value the simulated sensors report. a, b and c are for types with three values, else b = c = 0.
 * Replaces an earlier value with the same channel and type. Returns -1 for an unknown type. */
int sn_sensor(int channel, int type, double a, double b, double c);
/* Free packets, packets waiting to be sent, and stock's error flags. */
void sn_queue(int* free_packets, int* waiting, int* error_flags);

/* Stock's own decoder for frames from the air. Returns the bytes written, or -1 if it refuses the frame.
 * Layout: header, path length byte, transport codes (4), payload length (2), path, payload. */
int sn_decode(const uint8_t* data, size_t n, uint8_t* out, size_t out_n);

#ifdef __cplusplus
}
#endif
