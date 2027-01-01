#include "functions.h"

#include <Mesh.h>
#include <SPIFFS.h>
#include <helpers/AdvertDataHelpers.h>
#include <helpers/BaseChatMesh.h>
#include <helpers/ClientACL.h>
#include <helpers/RegionMap.h>
#include <helpers/RoutingPolicy.h>
#include <helpers/SimpleMeshTables.h>
#include <helpers/StaticPoolPacketManager.h>
#include <target.h>

#include <memory>

#include "MyMesh.h"  // the repeater's
#include "runtime.h"

#define API extern "C" __attribute__((visibility("default")))

namespace {

const size_t MAX_WIRE = 255;

struct Clock : mesh::MillisecondClock {
  unsigned long getMillis() override { return sim_millis; }
};
struct FixedTime : mesh::RTCClock {
  uint32_t now = 0;
  uint32_t getCurrentTime() override { return now; }
  void setCurrentTime(uint32_t t) override { now = t; }
};
struct Counter : mesh::RNG {
  uint8_t next = 0;
  void random(uint8_t* out, size_t n) override {
    while (n--) *out++ = next++;
  }
};
// Keeps the frame instead of sending it.
struct Tap : mesh::Radio {
  std::vector<uint8_t> frame;
  int recvRaw(uint8_t*, int) override { return 0; }
  uint32_t getEstAirtimeFor(int len) override { return len; }
  float packetScore(float, int) override { return 1; }
  bool startSendRaw(const uint8_t* b, int len) override {
    frame.assign(b, b + len);
    return true;
  }
  bool isSendComplete() override { return true; }
  void onSendFinished() override {}
  bool isInRecvMode() const override { return true; }
};

struct Parts {
  Clock clock;
  FixedTime time;
  Counter random;
  Tap radio;
  StaticPoolPacketManager packets{4};
  SimpleMeshTables tables;

  void forget() {
    random.next = 0;
    radio.frame.clear();
    tables = SimpleMeshTables();
  }
};

struct Sender : Parts, mesh::Mesh {
  Sender() : Mesh(radio, clock, random, time, packets, tables) { begin(); }
  // One for all calls, because stock never frees a packet pool.
  static Sender& fresh() {
    static Sender sender;
    sender.forget();
    return sender;
  }
};

template <class Node>
void send_waiting(Node& node) {
  for (int i = 0; i < 1000 && node.radio.frame.empty(); i++) {
    sim_millis += 10;
    node.loop();
  }
  for (int i = 0; i < 2; i++) {  // returns the packet to its pool
    sim_millis += 10;
    node.loop();
  }
}

mesh::LocalIdentity identity(const uint8_t prv[64]) {
  mesh::LocalIdentity id;
  id.readFrom(prv, PRV_KEY_SIZE);
  return id;
}

struct Chat : Parts, BaseChatMesh {
  Chat() : BaseChatMesh(radio, clock, random, time, packets, tables) { begin(); }
  static Chat& fresh() {
    static Chat chat;
    chat.forget();
    chat.resetContacts();
    return chat;
  }
  void onDiscoveredContact(ContactInfo&, bool, uint8_t, const uint8_t*) override {}
  ContactInfo* processAck(const uint8_t*) override { return nullptr; }
  void onContactPathUpdated(const ContactInfo&) override {}
  void onMessageRecv(const ContactInfo&, mesh::Packet*, uint32_t, const char*) override {}
  void onCommandDataRecv(const ContactInfo&, mesh::Packet*, uint32_t, const char*) override {}
  void onCLICommandRecv(const ContactInfo&, mesh::Packet*, uint32_t, const char*, char*) override {}
  void onSignedMessageRecv(const ContactInfo&, mesh::Packet*, uint32_t, const uint8_t*, const char*) override {}
  uint32_t calcFloodTimeoutMillisFor(uint32_t t) const override { return t; }
  uint32_t calcDirectTimeoutMillisFor(uint32_t t, uint8_t) const override { return t; }
  void onSendTimeout() override {}
  void onChannelMessageRecv(const mesh::GroupChannel&, mesh::Packet*, uint32_t, const char*) override {}
  uint8_t onContactRequest(const ContactInfo&, uint32_t, const uint8_t*, uint8_t, uint8_t*) override { return 0; }
  void onContactResponse(const ContactInfo&, const uint8_t*, uint8_t) override {}

  ContactInfo& know(const uint8_t pub[32]) {
    ContactInfo c{};
    memcpy(c.id.pub_key, pub, PUB_KEY_SIZE);
    c.type = ADV_TYPE_CHAT;
    c.out_path_len = 0;  // a neighbour, so answers come back direct and in the clear
    addContact(c);
    return *lookupContactByPubKey(pub, PUB_KEY_SIZE);
  }
  void receive(mesh::Packet* p) { onRecvPacket(p); }
};

struct Regions {
  TransportKeyStore keys;
  RegionMap map{keys};
};
std::unique_ptr<Regions> regions(new Regions);
int id_of(const RegionEntry* r) { return r ? r->id : -1; }

std::unique_ptr<ClientACL> clients(new ClientACL);
// v1.18.0 does not know shared logins. There the second of each pair is used, because the first does not compile.
template <class Table>
auto put_client(Table& t, const mesh::Identity& id, uint8_t permissions, bool shared, int)
    -> decltype(t.putClient(id, permissions, shared)) {
  return t.putClient(id, permissions, shared);
}
template <class Table>
ClientInfo* put_client(Table& t, const mesh::Identity& id, uint8_t permissions, bool, long) {
  return t.putClient(id, permissions);
}
template <class Client>
auto shared_login(const Client& c, int) -> decltype(c.shared_login) {
  return c.shared_login;
}
template <class Client>
bool shared_login(const Client&, long) {
  return false;
}

// A repeater, for the functions that depend on its settings.
struct Script : mesh::RNG {
  uint32_t next = 0;
  void random(uint8_t* out, size_t n) override { memcpy(out, &next, n < 4 ? n : 4); }
};
struct Repeater : MyMesh {
  static Repeater& get() {
    static Script script;
    static Clock clock;
    static SimpleMeshTables tables;
    static Repeater r(script, clock, tables);
    return r;
  }
  Script& script;
  using MyMesh::calcRxDelay;
  using MyMesh::getDirectRetransmitDelay;
  using MyMesh::getRetransmitDelay;

private:
  Repeater(Script& s, Clock& c, SimpleMeshTables& t) : MyMesh(board, radio_driver, c, s, rtc_clock, t), script(s) {
    s.next = 5;
    MyMesh::begin(&SPIFFS);
  }
};

mesh::Packet packet_of(uint8_t header, uint8_t path_len, const uint8_t* payload, size_t n) {
  mesh::Packet p;
  p.header = header;
  p.path_len = path_len;
  p.payload_len = n > MAX_PACKET_PAYLOAD ? MAX_PACKET_PAYLOAD : n;
  if (payload) memcpy(p.payload, payload, p.payload_len);
  return p;
}

}  // namespace

API int sn_fn_abi() { return SN_FN_ABI; }

API void sn_fn_sha256(const uint8_t* a, size_t a_n, const uint8_t* b, size_t b_n, uint8_t* out, size_t out_n) {
  mesh::Utils::sha256(out, out_n, a, (int)a_n, b, (int)b_n);
}
API void sn_fn_packet_hash(uint8_t header, uint8_t path_len, const uint8_t* payload, size_t n, uint8_t out[8]) {
  packet_of(header, path_len, payload, n).calculatePacketHash(out);
}
API int sn_fn_seal(const uint8_t secret[32], const uint8_t* plain, size_t n, uint8_t* out) {
  return mesh::Utils::encryptThenMAC(secret, out, plain, (int)n);
}
API int sn_fn_open(const uint8_t secret[32], const uint8_t* sealed, size_t n, uint8_t* out) {
  return mesh::Utils::MACThenDecrypt(secret, out, sealed, (int)n);
}
API void sn_fn_keypair(const uint8_t seed[32], uint8_t pub[32], uint8_t prv[64]) {
  struct Seed : mesh::RNG {
    const uint8_t* from;
    void random(uint8_t* out, size_t n) override { memcpy(out, from, n); }
  } source;
  source.from = seed;
  mesh::LocalIdentity id(&source);
  memcpy(pub, id.pub_key, PUB_KEY_SIZE);
  id.writeTo(prv, PRV_KEY_SIZE);
}
API void sn_fn_public_key(const uint8_t prv[64], uint8_t pub[32]) { memcpy(pub, identity(prv).pub_key, PUB_KEY_SIZE); }
API int sn_fn_key_valid(const uint8_t prv[64]) { return mesh::LocalIdentity::validatePrivateKey(prv); }
API void sn_fn_shared_secret(const uint8_t prv[64], const uint8_t other_pub[32], uint8_t out[32]) {
  identity(prv).calcSharedSecret(out, other_pub);
}
API void sn_fn_sign(const uint8_t prv[64], const uint8_t* message, size_t n, uint8_t out[64]) {
  identity(prv).sign(out, message, (int)n);
}
API int sn_fn_verify(const uint8_t pub[32], const uint8_t* message, size_t n, const uint8_t signature[64]) {
  return mesh::Identity(pub).verify(signature, message, (int)n);
}

API int sn_fn_channel_hash(const uint8_t secret[32], uint8_t* out) {
  Chat& chat = Chat::fresh();
  ChannelDetails channel{};
  memcpy(channel.channel.secret, secret, sizeof channel.channel.secret);
  if (!chat.setChannel(0, channel) || !chat.getChannel(0, channel)) return -1;
  memcpy(out, channel.channel.hash, PATH_HASH_SIZE);
  return PATH_HASH_SIZE;
}
API int sn_fn_text_expected_ack(const uint8_t sender_prv[64], const uint8_t to_pub[32], uint32_t time, uint8_t attempt,
                                const char* text, uint8_t expected[4]) {
  Chat& chat = Chat::fresh();
  chat.self_id = identity(sender_prv);
  uint32_t code, timeout;
  if (chat.sendMessage(chat.know(to_pub), time, attempt, text, code, timeout) == MSG_SEND_FAILED) return -1;
  send_waiting(chat);
  memcpy(expected, &code, 4);
  return 4;
}
API int sn_fn_text_ack(const uint8_t receiver_prv[64], const uint8_t sender_pub[32], const uint8_t* data, size_t n,
                       uint8_t out[6]) {
  Chat& chat = Chat::fresh();
  chat.self_id = identity(receiver_prv);
  chat.know(sender_pub);
  uint8_t secret[PUB_KEY_SIZE];
  chat.self_id.calcSharedSecret(secret, sender_pub);

  Sender& sender = Sender::fresh();
  memcpy(sender.self_id.pub_key, sender_pub, PUB_KEY_SIZE);
  mesh::Packet* p = sender.createDatagram(PAYLOAD_TYPE_TXT_MSG, chat.self_id, secret, data, n);
  if (!p) return -1;
  p->header |= ROUTE_TYPE_DIRECT;
  chat.receive(p);
  sender.releasePacket(p);
  send_waiting(chat);
  const auto& frame = chat.radio.frame;
  if (frame.size() < 2 || frame.size() > 8) return 0;
  memcpy(out, frame.data() + 2, frame.size() - 2);
  return (int)frame.size() - 2;
}

API int sn_fn_packet(const sn_fn_packet_spec* s, uint8_t* wire, size_t wire_n) {
  Sender& sender = Sender::fresh();
  sender.time.now = s->time;
  sender.random.next = s->random;
  if (s->sender_prv) sender.self_id = identity(s->sender_prv);
  mesh::Identity peer;
  uint8_t secret[PUB_KEY_SIZE] = {};
  if (s->sender_prv && s->peer_pub) {
    peer = mesh::Identity(s->peer_pub);
    sender.self_id.calcSharedSecret(secret, peer);
  }

  mesh::Packet* p = nullptr;
  switch (s->type) {
    case PAYLOAD_TYPE_REQ:
    case PAYLOAD_TYPE_RESPONSE:
    case PAYLOAD_TYPE_TXT_MSG:
      p = sender.createDatagram(s->type, peer, secret, s->plain, s->plain_n);
      break;
    case PAYLOAD_TYPE_ACK:
      if (s->plain_n <= 6) p = sender.createAck(s->plain, s->plain_n);
      break;
    case PAYLOAD_TYPE_ADVERT:
      p = sender.createAdvert(sender.self_id, s->plain, s->plain_n);
      break;
    case PAYLOAD_TYPE_GRP_TXT:
    case PAYLOAD_TYPE_GRP_DATA: {
      mesh::GroupChannel channel;
      memcpy(channel.secret, s->channel, sizeof channel.secret);
      sn_fn_channel_hash(s->channel, channel.hash);
      p = sender.createGroupDatagram(s->type, channel, s->plain, s->plain_n);
      break;
    }
    case PAYLOAD_TYPE_ANON_REQ:
      p = sender.createAnonDatagram(s->type, sender.self_id, peer, secret, s->plain, s->plain_n);
      break;
    case PAYLOAD_TYPE_PATH:
      p = sender.createPathReturn(peer, secret, s->returned_path, s->returned_path_len, s->extra_type, s->plain,
                                   s->plain_n);
      break;
    case PAYLOAD_TYPE_TRACE:
      if (s->path_len <= MAX_PATH_SIZE) p = sender.createTrace(s->tag, s->auth, s->flags);
      break;
    case PAYLOAD_TYPE_MULTIPART:
      if (s->plain_n <= 6) p = sender.createMultiAck(s->plain, s->plain_n, s->remaining);
      break;
    case PAYLOAD_TYPE_CONTROL:
      p = sender.createControlData(s->plain, s->plain_n);
      break;
    case PAYLOAD_TYPE_RAW_CUSTOM:
      p = sender.createRawData(s->plain, s->plain_n);
      break;
  }
  if (!p) return -1;

  uint16_t codes[2] = {0, 0};
  if (s->region_key) {
    TransportKey key;
    memcpy(key.key, s->region_key, sizeof key.key);
    codes[0] = key.calcTransportCode(p);
  }
  switch (s->route) {
    case ROUTE_TYPE_TRANSPORT_FLOOD: sender.sendFlood(p, codes, 0, s->hash_size); break;
    case ROUTE_TYPE_FLOOD: sender.sendFlood(p, 0, s->hash_size); break;
    case ROUTE_TYPE_DIRECT: sender.sendDirect(p, s->path, s->path_len); break;
    case ROUTE_TYPE_TRANSPORT_DIRECT: sender.sendZeroHop(p, codes); break;
  }
  send_waiting(sender);
  const auto& frame = sender.radio.frame;
  if (frame.empty() || frame.size() > wire_n) return -1;
  memcpy(wire, frame.data(), frame.size());
  return (int)frame.size();
}

API void sn_fn_region_key(const char* name, uint8_t out[16]) {
  Regions fresh;
  RegionEntry entry{};
  entry.id = 1;
  StrHelper::strncpy(entry.name, name, sizeof entry.name);
  TransportKey keys[4] = {};
  fresh.map.getTransportKeysFor(entry, keys, 4);
  memcpy(out, keys[0].key, sizeof keys[0].key);
}
API uint16_t sn_fn_transport_code(const uint8_t key[16], uint8_t type, const uint8_t* payload, size_t n) {
  TransportKey k;
  memcpy(k.key, key, sizeof k.key);
  mesh::Packet p = packet_of((uint8_t)(type << PH_TYPE_SHIFT), 0, payload, n);
  return k.calcTransportCode(&p);
}
API void sn_fn_region_reset() { regions.reset(new Regions); }
API int sn_fn_region_put(const char* name, uint16_t parent, uint16_t id) {
  if (regions->map.getCount() >= MAX_REGION_ENTRIES && !regions->map.findByName(name)) return -1;
  return id_of(regions->map.putRegion(name, parent, id));
}
API int sn_fn_region_set_flags(uint16_t id, uint8_t flags) {
  RegionEntry* r = regions->map.findById(id);
  if (!r) return -1;
  r->flags = flags;
  return 0;
}
API int sn_fn_region_set_home(uint16_t id) {
  RegionEntry* r = regions->map.findById(id);
  if (r) regions->map.setHomeRegion(r);
  return r ? 0 : -1;
}
API int sn_fn_region_set_default(uint16_t id) {
  RegionEntry* r = regions->map.findById(id);
  if (r) regions->map.setDefaultRegion(r);
  return r ? 0 : -1;
}
API int sn_fn_region_home() { return id_of(regions->map.getHomeRegion()); }
API int sn_fn_region_default() { return id_of(regions->map.getDefaultRegion()); }
API int sn_fn_region_remove(uint16_t id) {
  RegionEntry* r = regions->map.findById(id);
  return r && regions->map.removeRegion(*r) ? 0 : -1;
}
API int sn_fn_region_find(const char* name) { return id_of(regions->map.findByName(name)); }
API int sn_fn_region_find_prefix(const char* prefix) {
  return strlen(prefix) >= sizeof(RegionEntry::name) ? -1 : id_of(regions->map.findByNamePrefix(prefix));
}
API int sn_fn_region_match(uint16_t code, uint8_t type, const uint8_t* payload, size_t n, uint8_t deny_mask) {
  mesh::Packet p = packet_of((uint8_t)(type << PH_TYPE_SHIFT), 0, payload, n);
  p.transport_codes[0] = code;
  return id_of(regions->map.findMatch(&p, deny_mask));
}
API int sn_fn_region_export(char* out, size_t n) { return (int)regions->map.exportTo(out, n); }
API int sn_fn_region_names(char* out, size_t n, uint8_t deny_mask, int invert) {
  return regions->map.exportNamesTo(out, (int)n, deny_mask, invert);
}

API int sn_fn_hop_limit_exceeded(uint8_t header, uint8_t path_len, uint16_t code, uint8_t max, uint8_t max_unscoped,
                                 uint8_t max_advert) {
  mesh::Packet p = packet_of(header, path_len, nullptr, 0);
  p.transport_codes[0] = code;
  p.transport_codes[1] = 0;
  return mesh::isFloodHopLimitExceeded(&p, max, max_unscoped, max_advert);
}
API int sn_fn_reply_route(int by_flood, int have_supplied_path, int have_out_path) {
  return mesh::chooseReplyRoute(by_flood, have_supplied_path, have_out_path);
}
API int sn_fn_reply_scope(int request_scope_known, int request_unscoped_flood, int default_scope_known) {
  return mesh::chooseReplyScope(request_scope_known, request_unscoped_flood, default_scope_known);
}

API void sn_fn_clients_reset() { clients.reset(new ClientACL); }
API int sn_fn_client_put(const uint8_t key[32], uint8_t permissions, int shared_login) {
  return put_client(*clients, mesh::Identity(key), permissions, shared_login, 0) != nullptr;
}
API int sn_fn_client_set_activity(const uint8_t key[32], uint32_t time) {
  ClientInfo* client = clients->getClient(key, PUB_KEY_SIZE);
  if (client) client->last_activity = time;
  return client != nullptr;
}
API int sn_fn_client_set_permissions(const uint8_t* key, size_t key_n, uint8_t permissions) {
  return clients->applyPermissions(mesh::LocalIdentity(), key, (int)key_n, permissions);
}
API int sn_fn_client_get(int index, sn_fn_client* out) {
  if (index < 0 || index >= clients->getNumClients()) return 0;
  const ClientInfo* client = clients->getClientByIdx(index);
  memcpy(out->key, client->id.pub_key, PUB_KEY_SIZE);
  out->permissions = client->permissions;
  out->shared_login = shared_login(*client, 0);
  out->last_activity = client->last_activity;
  return 1;
}

API void sn_fn_set_radio(float bw_khz, uint8_t sf, uint8_t cr) {
  Repeater::get();  // its start sets the radio, so it has to come first
  radio_driver.setParams(LORA_FREQ, bw_khz, sf, cr);
}
API float sn_fn_packet_score(float snr, int len) { return radio_driver.packetScore(snr, len); }
API int sn_fn_rx_delay(float base, float score, uint32_t airtime_ms) {
  Repeater& r = Repeater::get();
  r.getNodePrefs()->rx_delay_base = base;
  return r.calcRxDelay(score, airtime_ms);
}
API uint32_t sn_fn_relay_delay_max(int direct, float factor, uint8_t path_len, size_t payload_n) {
  Repeater& r = Repeater::get();
  (direct ? r.getNodePrefs()->direct_tx_delay_factor : r.getNodePrefs()->tx_delay_factor) = factor;
  mesh::Packet p = packet_of(0, path_len, nullptr, payload_n);
  // The repeater takes a random number modulo (longest + 1), so a number comes back unchanged
  // exactly when it is not above the longest.
  uint32_t low = 0, high = 1u << 30;
  while (low < high) {
    uint32_t mid = low + (high - low + 1) / 2;
    r.script.next = mid;
    uint32_t picked = direct ? r.getDirectRetransmitDelay(&p) : r.getRetransmitDelay(&p);
    if (picked == mid) {
      low = mid;
    } else {
      high = mid - 1;
    }
  }
  return low;
}
API void sn_fn_packet_limits(float bw_khz, uint8_t sf, uint8_t cr, uint32_t* preamble_ms, uint32_t* payload_ms) {
  sn_fn_set_radio(bw_khz, sf, cr);
  PacketMillis m = radio_driver.calcMaxPacketMillis(sf, bw_khz, cr, RadioLibWrapper::preambleLengthForSF(sf));
  *preamble_ms = m.preambleMillis;
  *payload_ms = m.payloadMillis;
}
API uint32_t sn_fn_time_on_air(float bw_khz, uint8_t sf, uint8_t cr, int preamble, size_t len) {
  return chip_airtime_us(bw_khz, sf, cr, preamble, len);
}
API void sn_fn_noise_reset() {
  Repeater::get();
  radio_driver.begin();
  uint8_t none[MAX_WIRE];
  radio_driver.recvRaw(none, sizeof none);  // starts receiving
}
API int sn_fn_noise_sample(float rssi, int restart) {
  if (restart) radio_driver.triggerNoiseFloorCalibrate(0);
  chip.rssi_now = rssi;
  radio_driver.loop();
  return radio_driver.getNoiseFloor();
}

API int sn_fn_telemetry(uint8_t channel, uint8_t type, const double value[3], uint8_t* out, size_t n) {
  CayenneLPP lpp(64);
  if (!lpp_add(lpp, channel, type, value) || lpp.getSize() > n) return -1;
  return lpp.copy(out);
}
