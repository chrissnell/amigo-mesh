/* Single functions of stock, called with explicit inputs. A library of its own, with no node in it.
 * Lengths are in bytes. A function that fills `out` returns the bytes written, or a negative number. */
#pragma once
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SN_FN_ABI 2
int sn_fn_abi(void);

/* Hashes, encryption, keys. */
void sn_fn_sha256(const uint8_t* a, size_t a_n, const uint8_t* b, size_t b_n, uint8_t* out, size_t out_n);
void sn_fn_packet_hash(uint8_t header, uint8_t path_len, const uint8_t* payload, size_t n, uint8_t out[8]);
int sn_fn_seal(const uint8_t secret[32], const uint8_t* plain, size_t n, uint8_t* out);
int sn_fn_open(const uint8_t secret[32], const uint8_t* sealed, size_t n, uint8_t* out); /* 0 = refused */
void sn_fn_keypair(const uint8_t seed[32], uint8_t pub[32], uint8_t prv[64]);
void sn_fn_public_key(const uint8_t prv[64], uint8_t pub[32]);
int sn_fn_key_valid(const uint8_t prv[64]);
void sn_fn_shared_secret(const uint8_t prv[64], const uint8_t other_pub[32], uint8_t out[32]);
void sn_fn_sign(const uint8_t prv[64], const uint8_t* message, size_t n, uint8_t out[64]);
int sn_fn_verify(const uint8_t pub[32], const uint8_t* message, size_t n, const uint8_t signature[64]);
int sn_fn_channel_hash(const uint8_t secret[32], uint8_t* out);

/* Acknowledgements. `expected` is the code the sender of a plain text waits for. */
int sn_fn_text_expected_ack(const uint8_t sender_prv[64], const uint8_t to_pub[32], uint32_t time, uint8_t attempt,
                            const char* text, uint8_t expected[4]);
/* What a chat node answers to the plain text `data` (time, type byte, text): 4 or 6 bytes, or 0. */
int sn_fn_text_ack(const uint8_t receiver_prv[64], const uint8_t sender_pub[32], const uint8_t* data, size_t n,
                   uint8_t out[6]);

/* A packet made and sent by stock's create... and send... functions. Fields a type does not use are ignored. */
typedef struct {
  uint8_t type, route;
  uint8_t hash_size;           /* flood: bytes for each hop */
  uint8_t path_len;            /* direct: packed length byte. For a trace, the number of path bytes. */
  uint8_t returned_path_len;   /* PATH: packed length byte of the path carried */
  uint8_t extra_type;          /* PATH */
  uint8_t remaining;           /* MULTIPART */
  uint8_t flags;               /* TRACE */
  uint8_t random;              /* first of the "random" bytes; each next one is one higher */
  uint32_t time;               /* ADVERT */
  uint32_t tag, auth;          /* TRACE */
  const uint8_t* sender_prv;   /* 64 bytes */
  const uint8_t* peer_pub;     /* 32 bytes */
  const uint8_t* channel;      /* 32 bytes */
  const uint8_t* region_key;   /* 16 bytes, for routes 0 and 3 */
  const uint8_t* path;
  const uint8_t* returned_path;
  const uint8_t* plain;
  size_t plain_n;
} sn_fn_packet_spec;
/* Returns -1 if stock refuses to make it. */
int sn_fn_packet(const sn_fn_packet_spec* spec, uint8_t* wire, size_t wire_n);

/* Regions. One table, emptied by sn_fn_region_reset. Ids are 0 for the wildcard, -1 for none. */
void sn_fn_region_key(const char* name, uint8_t out[16]);
uint16_t sn_fn_transport_code(const uint8_t key[16], uint8_t type, const uint8_t* payload, size_t n);
void sn_fn_region_reset(void);
int sn_fn_region_put(const char* name, uint16_t parent, uint16_t id); /* id 0: the next free one */
int sn_fn_region_set_flags(uint16_t id, uint8_t flags);
int sn_fn_region_set_home(uint16_t id);
int sn_fn_region_set_default(uint16_t id);
int sn_fn_region_home(void);
int sn_fn_region_default(void);
int sn_fn_region_remove(uint16_t id);
int sn_fn_region_find(const char* name);
int sn_fn_region_find_prefix(const char* prefix);
int sn_fn_region_match(uint16_t code, uint8_t type, const uint8_t* payload, size_t n, uint8_t deny_mask);
int sn_fn_region_export(char* out, size_t n);
int sn_fn_region_names(char* out, size_t n, uint8_t deny_mask, int invert);

/* Policy. */
int sn_fn_hop_limit_exceeded(uint8_t header, uint8_t path_len, uint16_t code, uint8_t max, uint8_t max_unscoped,
                             uint8_t max_advert);
int sn_fn_reply_route(int by_flood, int have_supplied_path, int have_out_path);
int sn_fn_reply_scope(int request_scope_known, int request_unscoped_flood, int default_scope_known);

/* The clients of a repeater, sensor or room. One table, emptied by sn_fn_clients_reset. */
typedef struct {
  uint8_t key[32];
  uint8_t permissions;
  uint8_t shared_login;
  uint32_t last_activity;
} sn_fn_client;
void sn_fn_clients_reset(void);
int sn_fn_client_put(const uint8_t key[32], uint8_t permissions, int shared_login); /* 0 = refused */
int sn_fn_client_set_activity(const uint8_t key[32], uint32_t time);                /* 0 = unknown */
int sn_fn_client_set_permissions(const uint8_t* key, size_t key_n, uint8_t permissions); /* 0 = refused */
int sn_fn_client_get(int index, sn_fn_client* out); /* 0 = past the end */

/* Radio timing. Set the radio first. */
void sn_fn_set_radio(float bw_khz, uint8_t sf, uint8_t cr);
float sn_fn_packet_score(float snr, int len);
int sn_fn_rx_delay(float base, float score, uint32_t airtime_ms);
/* The longest delay a repeater picks before relaying; it picks evenly from 0 to this, inclusive. */
uint32_t sn_fn_relay_delay_max(int direct, float factor, uint8_t path_len, size_t payload_n);
void sn_fn_packet_limits(float bw_khz, uint8_t sf, uint8_t cr, uint32_t* preamble_ms, uint32_t* payload_ms);
uint32_t sn_fn_time_on_air(float bw_khz, uint8_t sf, uint8_t cr, int preamble, size_t len);
/* One noise floor sample; `restart` begins a new round, as every 2 s. Returns the floor. */
int sn_fn_noise_sample(float rssi, int restart);
void sn_fn_noise_reset(void);

/* CustomSX1262 on a fake SPI bus. */
void sn_fn_activity_start(uint32_t preamble_ms, uint32_t payload_ms);
int sn_fn_activity(uint32_t now_ms, uint16_t irq_flags, uint16_t* cleared);
/* The commands that change the chip, each as a length byte and its bytes. Heltec V4 settings. */
int sn_fn_chip_start_log(uint8_t* out, size_t n);
int sn_fn_chip_params_log(float freq_mhz, float bw_khz, uint8_t sf, uint8_t cr, uint8_t* out, size_t n);

/* Telemetry, and numbers in text commands. */
int sn_fn_telemetry(uint8_t channel, uint8_t type, const double value[3], uint8_t* out, size_t n);
enum { SN_FN_STRTOF, SN_FN_ATOF, SN_FN_ATOI, SN_FN_CLI_ATOI, SN_FN_HEX };
double sn_fn_parse_number(int kind, const char* text);
int sn_fn_format_number(float v, int three_places, char* out, size_t n);

#ifdef __cplusplus
}
#endif
