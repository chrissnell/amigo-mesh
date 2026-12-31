// Memory for one library. It is always cleared and always at the same offsets, which makes runs
// repeatable whatever else the process allocates. All of it goes when the library is unloaded.
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <new>

#if defined(__SANITIZE_ADDRESS__)
#define SIM_SANITIZED 1
#elif defined(__has_feature)
#if __has_feature(address_sanitizer)
#define SIM_SANITIZED 1
#endif
#endif

#ifdef SIM_SANITIZED
// The sanitizer has to see every block on its own, so its allocator is used, cleared.
static void* take(size_t n) { return calloc(1, n ? n : 1); }
static void give(void* p) { free(p); }
#else

static const size_t ARENA_BYTES = 16u << 20;
static const size_t ALIGN = 16;
static const int CLASSES = 25;

struct Block {
  size_t size_class;
  Block* next_free;
};
static_assert(sizeof(Block) == ALIGN, "a block's header keeps its contents aligned");

alignas(ALIGN) static uint8_t arena[ARENA_BYTES];
static size_t used = 0;
static Block* free_blocks[CLASSES];

static size_t bytes_of(size_t size_class) { return (size_t)1 << size_class; }

static void* take(size_t n) {
  size_t c = 4;
  while (bytes_of(c) < n && c < CLASSES) c++;
  if (c >= CLASSES) return nullptr;
  Block* b = free_blocks[c];
  if (b) {
    free_blocks[c] = b->next_free;
  } else {
    if (used + sizeof(Block) + bytes_of(c) > ARENA_BYTES) {
      fprintf(stderr, "amigo-stock: a simulated node ran out of memory\n");
      return nullptr;
    }
    b = (Block*)(arena + used);
    used += sizeof(Block) + bytes_of(c);
    b->size_class = c;
  }
  b->next_free = nullptr;
  memset(b + 1, 0, bytes_of(c));
  return b + 1;
}

static void give(void* p) {
  if (!p) return;
  uint8_t* at = (uint8_t*)p;
  if (at < arena || at >= arena + ARENA_BYTES) {
    fprintf(stderr, "amigo-stock: freed memory that did not come from this library\n");
    abort();
  }
  Block* b = (Block*)p - 1;
  b->next_free = free_blocks[b->size_class];
  free_blocks[b->size_class] = b;
}

// Stock's libraries also call these. They are not exported, so nothing outside this library is affected.
extern "C" {
void* malloc(size_t n) { return take(n); }
void* calloc(size_t count, size_t n) { return n && count > ARENA_BYTES / n ? nullptr : take(count * n); }
void free(void* p) { give(p); }
void* realloc(void* p, size_t n) {
  void* fresh = take(n);
  if (p && fresh) {
    size_t old = bytes_of(((Block*)p - 1)->size_class);
    memcpy(fresh, p, old < n ? old : n);
  }
  if (fresh) give(p);
  return fresh;
}
}
#endif

static void* take_or_abort(size_t n) {
  void* p = take(n);
  if (!p) abort();
  return p;
}
void* operator new(size_t n) { return take_or_abort(n); }
void* operator new[](size_t n) { return take_or_abort(n); }
void operator delete(void* p) noexcept { give(p); }
void operator delete[](void* p) noexcept { give(p); }
void operator delete(void* p, size_t) noexcept { give(p); }
void operator delete[](void* p, size_t) noexcept { give(p); }
