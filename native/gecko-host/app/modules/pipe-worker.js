/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

/* eslint-env worker */
/* global ctypes */

// Blocking reads of the command pipe on a worker thread (the pattern of toolkit's
// Subprocess worker). nsIInputStreamPump over a file stream only delivers a pipe's
// bytes when a 64 KiB segment fills or at EOF, which is useless for an interactive pipe.
"use strict";

// poll(2) with a timeout keeps the loop interruptible: a worker stuck in read(2) cannot be
// terminated, and that blocks the whole process at shutdown. The descriptor is the control
// socket, which the main thread writes to and keeps non-blocking: a read that finds nothing
// (EAGAIN) or is interrupted is no end of the channel.
onmessage = ({ data: { fd, linux } }) => {
  const libc = ctypes.open(linux ? "libc.so.6" : ctypes.libraryName("System"));
  const read = libc.declare("read", ctypes.default_abi, ctypes.ssize_t,
    ctypes.int, ctypes.voidptr_t, ctypes.size_t);
  const pollfd = new ctypes.StructType("pollfd",
    [{ fd: ctypes.int }, { events: ctypes.short }, { revents: ctypes.short }]);
  const poll = libc.declare("poll", ctypes.default_abi, ctypes.int,
    pollfd.ptr, ctypes.unsigned_int, ctypes.int);
  const POLLIN = 0x0001;
  const EAGAIN = linux ? 11 : 35;
  const EINTR = 4;
  const state = new pollfd({ fd, events: POLLIN, revents: 0 });
  for (;;) {
    if (poll(state.address(), 1, 200) <= 0) {
      continue;
    }
    const buffer = new ArrayBuffer(65536);
    const count = Number(read(fd, buffer, buffer.byteLength));
    if (count < 0 && (ctypes.errno == EAGAIN || ctypes.errno == EINTR)) {
      continue;
    }
    if (count <= 0) {
      postMessage({ closed: true });
      break;
    }
    const bytes = buffer.slice(0, count);
    postMessage({ bytes }, [bytes]);
  }
  libc.close();
};
