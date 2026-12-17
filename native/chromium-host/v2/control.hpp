#pragma once
// Control channel of the v2 Chromium host: axio-control/1, JSON lines on the socket the
// shell's supervisor passes at fd 3 (contract §21, crates/native-engine).
//
// Writer (contract §7.4 "control pipe backpressure", §21.8 per-tab fairness): CEF's UI
// thread never writes the socket. It hands each event to ControlWriter, whose own thread
// writes it. Untargeted lines (heartbeat, completed, fatal) go first; every target has its
// own queue and the writer serves the targets round-robin, one line each, so a page that
// floods its tab's queue delays only that tab. Per target:
//   - critical events (commit, first_paint, completed, closed, tab state) keep their order
//     and are never dropped;
//   - latest-state events (title, loading, url within a document, cursor-like notices) keep
//     only the newest value per key;
//   - log lines (console) are a ring of 256; the oldest is dropped and counted.
// A writer that cannot write (the shell stopped reading) waits on the socket; nothing else
// does. The UI thread never blocks and the pages run at full speed, so the queue grows at
// the pages' rate. Latest-state and log lines stay bounded by kind; critical events are not,
// and once 64 MiB of them wait unwritten the host ends with `fatal {control_backlog}`
// (status 65). A page decides how fast that comes: a reload loop in hidden tabs took about
// a minute with the shell's thread stuck (re-check 2); a shell that reads, even slowly,
// never gets there.
#include <fcntl.h>
#include <poll.h>
#include <unistd.h>
#include <atomic>
#include <cerrno>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <deque>
#include <functional>
#include <map>
#include <mutex>
#include <string>
#include <thread>

namespace axio::v2 {

enum class EventClass { Critical, Latest, Log };

class ControlWriter {
 public:
  static constexpr size_t MaxLog = 256;
  static constexpr size_t MaxCriticalBytes = 64u << 20;

  void start(int fd) {
    fd_ = fd;
    thread_ = std::thread([this] { run(); });
  }
  void emit(uint64_t target, EventClass cls, const std::string& line, const std::string& key = std::string()) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (stopping_) return;
    Queue& q = queues_[target];
    switch (cls) {
      case EventClass::Critical:
        q.critical.push_back(line);
        criticalBytes_ += line.size();
        if (criticalBytes_ > MaxCriticalBytes) { overflow_ = true; }
        break;
      case EventClass::Latest: {
        auto it = q.latest.find(key);
        if (it == q.latest.end()) { q.latest.emplace(key, line); q.latestOrder.push_back(key); }
        else { it->second = line; ++coalesced_; }
        break;
      }
      case EventClass::Log:
        if (q.log.size() >= MaxLog) { q.log.pop_front(); ++droppedLog_; }
        q.log.push_back(line);
        break;
    }
    cv_.notify_one();
  }
  // Waits until every queued line is written (or `ms` passed). For shutdown.
  void drain(int ms) {
    std::unique_lock<std::mutex> lock(mutex_);
    idle_.wait_for(lock, std::chrono::milliseconds(ms), [this] { return pendingLocked() == 0 || failed_; });
  }
  void stop() {
    { std::lock_guard<std::mutex> lock(mutex_); stopping_ = true; }
    cv_.notify_all();
    if (thread_.joinable()) thread_.join();
  }
  bool failed() const { return failed_ || overflow_; }
  uint64_t droppedLog() const { return droppedLog_; }
  uint64_t coalesced() const { return coalesced_; }

 private:
  struct Queue {
    std::deque<std::string> critical, log;
    std::map<std::string, std::string> latest;
    std::deque<std::string> latestOrder;
  };
  size_t pendingLocked() const {
    size_t n = 0;
    for (const auto& [t, q] : queues_) n += q.critical.size() + q.latest.size() + q.log.size();
    return n;
  }
  bool takeLocked(std::string& out) {
    if (queues_.empty()) return false;
    // The host's own lines (target 0: heartbeat, completed, fatal) before any target's.
    if (auto own = queues_.find(0); own != queues_.end() && !own->second.critical.empty()) {
      out = std::move(own->second.critical.front());
      own->second.critical.pop_front();
      criticalBytes_ -= out.size();
      if (own->second.critical.empty() && own->second.latest.empty() && own->second.log.empty()) queues_.erase(own);
      return true;
    }
    auto it = queues_.upper_bound(lastTarget_);
    for (size_t visited = 0; visited <= queues_.size(); ++visited) {
      if (it == queues_.end()) it = queues_.begin();
      Queue& q = it->second;
      bool got = false;
      if (!q.critical.empty()) {
        out = std::move(q.critical.front()); q.critical.pop_front(); criticalBytes_ -= out.size(); got = true;
      } else if (!q.latestOrder.empty()) {
        std::string key = q.latestOrder.front(); q.latestOrder.pop_front();
        out = std::move(q.latest[key]); q.latest.erase(key); got = true;
      } else if (!q.log.empty()) {
        out = std::move(q.log.front()); q.log.pop_front(); got = true;
      }
      if (got) {
        lastTarget_ = it->first;
        if (q.critical.empty() && q.latest.empty() && q.log.empty()) queues_.erase(it);
        return true;
      }
      it = queues_.erase(it);
    }
    return false;
  }
  void run() {
    for (;;) {
      std::string line;
      {
        std::unique_lock<std::mutex> lock(mutex_);
        cv_.wait(lock, [this] { return stopping_ || pendingLocked() > 0; });
        if (!takeLocked(line)) {
          idle_.notify_all();
          if (stopping_) return;
          continue;
        }
      }
      line.push_back('\n');
      size_t at = 0;
      while (at < line.size()) {
        ssize_t n = write(fd_, line.data() + at, line.size() - at);
        if (n > 0) { at += size_t(n); continue; }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && errno == EAGAIN) { pollfd p{fd_, POLLOUT, 0}; poll(&p, 1, 100); continue; }
        failed_ = true;
        idle_.notify_all();
        return;
      }
      std::lock_guard<std::mutex> lock(mutex_);
      if (pendingLocked() == 0) idle_.notify_all();
    }
  }

  int fd_ = -1;
  std::thread thread_;
  std::mutex mutex_;
  std::condition_variable cv_, idle_;
  std::map<uint64_t, Queue> queues_;
  uint64_t lastTarget_ = 0;
  size_t criticalBytes_ = 0;
  bool stopping_ = false;
  std::atomic<bool> failed_{false}, overflow_{false};
  std::atomic<uint64_t> droppedLog_{0}, coalesced_{0};
};

// Reads JSON lines of at most `maxLine` bytes (contract §21.1: 64 KiB) from `fd` on its own thread.
// `onLine` gets each complete line; `onEnd` gets "eof", "line_too_long" or "read_error" once.
class ControlReader {
 public:
  static constexpr size_t MaxLine = 64 * 1024;
  void start(int fd, std::function<void(std::string&&)> onLine, std::function<void(const char*)> onEnd) {
    fd_ = fd;
    thread_ = std::thread([this, onLine = std::move(onLine), onEnd = std::move(onEnd)] {
      std::string pending;
      char buffer[16384];
      for (;;) {
        ssize_t n = read(fd_, buffer, sizeof(buffer));
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) { onEnd(n == 0 ? "eof" : "read_error"); return; }
        size_t start = 0;
        for (ssize_t i = 0; i < n; ++i) {
          if (buffer[i] != '\n') continue;
          pending.append(buffer + start, size_t(i) - start);
          start = size_t(i) + 1;
          if (pending.size() > MaxLine) { onEnd("line_too_long"); return; }
          onLine(std::move(pending));
          pending.clear();
        }
        pending.append(buffer + start, size_t(n) - start);
        if (pending.size() > MaxLine) { onEnd("line_too_long"); return; }
      }
    });
    thread_.detach();
  }
 private:
  int fd_ = -1;
  std::thread thread_;
};

// Reads exactly one line (at most `max` bytes) from `fd` before anything else runs.
inline bool readLine(int fd, std::string& out, size_t max, int timeoutMs) {
  out.clear();
  auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(timeoutMs);
  for (;;) {
    int left = int(std::chrono::duration_cast<std::chrono::milliseconds>(deadline - std::chrono::steady_clock::now()).count());
    if (left <= 0) return false;
    pollfd p{fd, POLLIN, 0};
    int r = poll(&p, 1, left);
    if (r < 0 && errno == EINTR) continue;
    if (r <= 0) return false;
    char c;
    ssize_t n = read(fd, &c, 1);  // one byte at a time: nothing after the line is consumed
    if (n < 0 && errno == EINTR) continue;
    if (n != 1) return false;
    if (c == '\n') return true;
    out.push_back(c);
    if (out.size() > max) return false;
  }
}

}  // namespace axio::v2
