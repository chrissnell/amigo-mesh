// A file system in memory. The host fills it before boot and reads it back.
#pragma once
#include <Arduino.h>

#include <map>
#include <memory>
#include <vector>

#define FILE_READ "r"
#define FILE_WRITE "w"
#define FILE_O_WRITE "w"

namespace fs {

using Bytes = std::shared_ptr<std::vector<uint8_t>>;
using Entry = std::pair<String, Bytes>;

struct Listing {
  std::vector<Entry> entries;
  size_t next = 0;
};

class File : public Stream {
  Bytes data;
  std::shared_ptr<Listing> listing;
  String full_path;
  size_t at = 0;
  bool writable = false;

public:
  using Print::write;
  File() {}
  File(Bytes bytes, bool write, size_t start, String path)
      : data(bytes), full_path(path), at(start), writable(write) {}
  File(std::shared_ptr<Listing> list, String path) : listing(list), full_path(path) {}

  size_t write(uint8_t c) override { return write(&c, 1); }
  size_t write(const uint8_t* b, size_t n) override {
    if (!data || !writable) return 0;
    if (at + n > data->size()) data->resize(at + n);
    if (n) memcpy(data->data() + at, b, n);
    at += n;
    return n;
  }
  int available() override { return data ? (int)(data->size() - at) : 0; }
  int read() override { return available() > 0 ? (*data)[at++] : -1; }
  int peek() override { return available() > 0 ? (*data)[at] : -1; }
  size_t read(uint8_t* b, size_t n) { return readBytes(b, n); }

  bool seek(uint32_t to) {
    if (!data || to > data->size()) return false;
    at = to;
    return true;
  }
  size_t position() const { return at; }
  size_t size() const { return data ? data->size() : 0; }
  void close() {
    data.reset();
    listing.reset();
  }
  operator bool() const { return data || listing; }

  const char* path() const { return full_path.c_str(); }
  const char* name() const {
    const char* slash = strrchr(path(), '/');
    return slash ? slash + 1 : path();
  }
  bool isDirectory() const { return (bool)listing; }
  File openNextFile(const char* = FILE_READ) {
    if (!listing || listing->next >= listing->entries.size()) return File();
    const Entry& e = listing->entries[listing->next++];
    return File(e.second, false, 0, e.first);
  }
};

class FS {
public:
  std::map<String, Bytes> files;

  File open(const char* path, const char* mode = FILE_READ, bool = false) {
    auto found = files.find(path);
    if (mode[0] == 'r') {
      if (found != files.end()) return File(found->second, mode[1] == '+', 0, path);
      return openDirectory(path);
    }
    if (found == files.end() || mode[0] == 'w') {
      files[path] = std::make_shared<std::vector<uint8_t>>();
      found = files.find(path);
    }
    return File(found->second, true, mode[0] == 'a' ? found->second->size() : 0, path);
  }
  File open(const String& path, const char* mode = FILE_READ, bool create = false) {
    return open(path.c_str(), mode, create);
  }
  bool exists(const char* path) { return files.count(path) > 0; }
  bool remove(const char* path) { return files.erase(path) > 0; }
  bool mkdir(const char*) { return true; }
  bool rmdir(const char*) { return true; }
  bool rename(const char* from, const char* to) {
    auto found = files.find(from);
    if (found == files.end()) return false;
    files[to] = found->second;
    files.erase(from);
    return true;
  }

private:
  File openDirectory(const char* path) {
    String prefix(path);
    if (prefix.length() == 0 || prefix.c_str()[prefix.length() - 1] != '/') prefix += "/";
    auto listing = std::make_shared<Listing>();
    for (auto& f : files) {
      if (strncmp(f.first.c_str(), prefix.c_str(), prefix.length()) == 0) listing->entries.push_back(f);
    }
    if (listing->entries.empty() && prefix.length() > 1) return File();
    return File(listing, path);
  }
};

struct SPIFFSFS : FS {
  bool begin(bool = false) { return true; }
  bool format() {
    files.clear();
    return true;
  }
  size_t totalBytes() { return 1500000; }
  size_t usedBytes() {
    size_t total = 0;
    for (auto& f : files) total += f.second->size();
    return total;
  }
};

}  // namespace fs
using fs::File;
