#pragma once
#include <stdint.h>
#include <sys/types.h>

// Starts argv[0] (an absolute path) as a session leader whose controlling terminal is a new PTY.
// Returns the child pid and stores the nonblocking, close-on-exec master in *master, or returns -1
// and stores errno (from the parent or from the child's failed chdir/exec) in *error.
pid_t holder_spawn(char *const argv[], char *const envp[], const char *cwd,
                   unsigned short cols, unsigned short rows, int *master, int *error);

// Foreground process group of the PTY, or -1.
pid_t holder_foreground_group(int master);

int holder_resize(int master, unsigned short cols, unsigned short rows);

// The user id of a Unix socket's peer.
int holder_peer_uid(int fd, uid_t *uid);

// What an event is about: a descriptor that can be read or written, a child that exited, a timer, a signal.
enum {
    HOLDER_READ = 1,
    HOLDER_WRITE = 2,
    HOLDER_EXIT = 3,
    HOLDER_TIMER = 4,
    HOLDER_SIGNAL = 5,
};

struct holder_event {
    uintptr_t ident;
    int filter;
};

// Must run before any thread starts: signals the queue will catch are blocked in every thread on Linux.
void holder_prepare_signals(const int *signals, int count);

// An event queue: kqueue on macOS, epoll on Linux. Close-on-exec.
int holder_queue(void);

// HOLDER_READ watches a newly opened descriptor; HOLDER_WRITE adds write readiness to one being read. HOLDER_EXIT
// watches child pid `ident` once, HOLDER_TIMER fires timer `ident` once after `seconds`, and HOLDER_SIGNAL delivers
// signal `ident` as an event instead of its default action.
int holder_add(int queue, uintptr_t ident, int filter, int seconds);

// Stops watching a descriptor for write readiness.
int holder_remove_write(int queue, int fd);

// Waits for events; returns how many, or -1 with errno.
int holder_wait(int queue, struct holder_event *events, int capacity);
