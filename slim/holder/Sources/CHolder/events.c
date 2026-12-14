#ifndef __APPLE__
#define _GNU_SOURCE // struct ucred
#endif
#include "CHolder.h"
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <sys/socket.h>
#include <unistd.h>

#ifdef __APPLE__

#include <sys/event.h>

void holder_prepare_signals(const int *signals, int count) { (void)signals; (void)count; }

int holder_peer_uid(int fd, uid_t *uid) {
    gid_t gid;
    return getpeereid(fd, uid, &gid);
}

int holder_queue(void) {
    int queue = kqueue();
    if (queue >= 0) fcntl(queue, F_SETFD, FD_CLOEXEC);
    return queue;
}

static int change(int queue, uintptr_t ident, int16_t filter, uint16_t flags, uint32_t fflags, intptr_t data) {
    struct kevent event;
    EV_SET(&event, ident, filter, flags, fflags, data, NULL);
    return kevent(queue, &event, 1, NULL, 0, NULL);
}

int holder_add(int queue, uintptr_t ident, int filter, int seconds) {
    switch (filter) {
    case HOLDER_READ: return change(queue, ident, EVFILT_READ, EV_ADD, 0, 0);
    case HOLDER_WRITE: return change(queue, ident, EVFILT_WRITE, EV_ADD, 0, 0);
    case HOLDER_EXIT: return change(queue, ident, EVFILT_PROC, EV_ADD | EV_ONESHOT, NOTE_EXIT, 0);
    case HOLDER_TIMER: return change(queue, ident, EVFILT_TIMER, EV_ADD | EV_ONESHOT, NOTE_SECONDS, seconds);
    case HOLDER_SIGNAL:
        // kqueue still reports a signal whose action is to ignore it.
        signal((int)ident, SIG_IGN);
        return change(queue, ident, EVFILT_SIGNAL, EV_ADD, 0, 0);
    default: errno = EINVAL; return -1;
    }
}

int holder_remove_write(int queue, int fd) { return change(queue, (uintptr_t)fd, EVFILT_WRITE, EV_DELETE, 0, 0); }

int holder_wait(int queue, struct holder_event *events, int capacity) {
    struct kevent received[64];
    if (capacity > 64) capacity = 64;
    int count = kevent(queue, NULL, 0, received, capacity, NULL);
    for (int index = 0; index < count; index++) {
        events[index].ident = received[index].ident;
        switch (received[index].filter) {
        case EVFILT_READ: events[index].filter = HOLDER_READ; break;
        case EVFILT_WRITE: events[index].filter = HOLDER_WRITE; break;
        case EVFILT_PROC: events[index].filter = HOLDER_EXIT; break;
        case EVFILT_TIMER: events[index].filter = HOLDER_TIMER; break;
        case EVFILT_SIGNAL: events[index].filter = HOLDER_SIGNAL; break;
        default: events[index].filter = 0; break;
        }
    }
    return count;
}

#else

#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/signalfd.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>

// What each registered descriptor stands for. A descriptor being read and written is registered once, with both
// interests; a child, a timer or the signals each have a descriptor of their own (pidfd, timerfd, signalfd).
enum { ENTRY_NONE, ENTRY_IO, ENTRY_EXIT, ENTRY_TIMER, ENTRY_SIGNAL };
struct entry { int kind; uintptr_t ident; uint32_t interest; };

static struct entry *entries;
static int entry_count;
static int signal_fd = -1;
static sigset_t caught;

static struct entry *entry_for(int fd) {
    if (fd < 0) return NULL;
    if (fd >= entry_count) {
        int count = entry_count ? entry_count : 64;
        while (count <= fd) count *= 2;
        struct entry *grown = realloc(entries, sizeof *grown * (size_t)count);
        if (!grown) return NULL;
        memset(grown + entry_count, 0, sizeof *grown * (size_t)(count - entry_count));
        entries = grown;
        entry_count = count;
    }
    return &entries[fd];
}

static int control(int queue, int fd, uint32_t interest) {
    struct epoll_event event = {.events = interest, .data.fd = fd};
    if (epoll_ctl(queue, EPOLL_CTL_MOD, fd, &event) == 0) return 0;
    if (errno != ENOENT) return -1;
    return epoll_ctl(queue, EPOLL_CTL_ADD, fd, &event);
}

static void forget(int queue, int fd) {
    epoll_ctl(queue, EPOLL_CTL_DEL, fd, NULL);
    close(fd);
    struct entry *entry = entry_for(fd);
    if (entry) *entry = (struct entry){0};
}

void holder_prepare_signals(const int *signals, int count) {
    sigset_t set;
    sigemptyset(&set);
    for (int index = 0; index < count; index++) sigaddset(&set, signals[index]);
    pthread_sigmask(SIG_BLOCK, &set, NULL);
}

int holder_peer_uid(int fd, uid_t *uid) {
    struct ucred credentials;
    socklen_t length = sizeof credentials;
    if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &credentials, &length) != 0) return -1;
    *uid = credentials.uid;
    return 0;
}

int holder_queue(void) { return epoll_create1(EPOLL_CLOEXEC); }

int holder_add(int queue, uintptr_t ident, int filter, int seconds) {
    switch (filter) {
    case HOLDER_READ: {
        // A descriptor number is reused once closed, so reading starts its registration afresh.
        struct entry *entry = entry_for((int)ident);
        if (!entry) return -1;
        *entry = (struct entry){.kind = ENTRY_IO, .ident = ident, .interest = EPOLLIN};
        return control(queue, (int)ident, entry->interest);
    }
    case HOLDER_WRITE: {
        struct entry *entry = entry_for((int)ident);
        if (!entry) return -1;
        entry->kind = ENTRY_IO;
        entry->ident = ident;
        entry->interest |= EPOLLOUT;
        return control(queue, (int)ident, entry->interest);
    }
    case HOLDER_EXIT: {
        int fd = (int)syscall(SYS_pidfd_open, (pid_t)ident, 0);
        if (fd < 0) return -1;
        struct entry *entry = entry_for(fd);
        if (!entry) { close(fd); return -1; }
        *entry = (struct entry){.kind = ENTRY_EXIT, .ident = ident, .interest = EPOLLIN};
        return control(queue, fd, EPOLLIN);
    }
    case HOLDER_TIMER: {
        int fd = -1;
        for (int index = 0; index < entry_count; index++) {
            if (entries[index].kind == ENTRY_TIMER && entries[index].ident == ident) { fd = index; break; }
        }
        if (fd < 0) {
            fd = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC | TFD_NONBLOCK);
            if (fd < 0) return -1;
        }
        struct itimerspec when = {.it_value = {.tv_sec = seconds > 0 ? seconds : 0, .tv_nsec = seconds > 0 ? 0 : 1}};
        struct entry *entry = entry_for(fd);
        if (!entry || timerfd_settime(fd, 0, &when, NULL) != 0) { close(fd); return -1; }
        *entry = (struct entry){.kind = ENTRY_TIMER, .ident = ident, .interest = EPOLLIN};
        return control(queue, fd, EPOLLIN);
    }
    case HOLDER_SIGNAL: {
        // signalfd reads only blocked signals, and an ignored signal is discarded rather than kept pending.
        int number = (int)ident;
        if (signal_fd < 0) sigemptyset(&caught);
        sigaddset(&caught, number);
        pthread_sigmask(SIG_BLOCK, &caught, NULL);
        signal(number, SIG_DFL);
        int fd = signalfd(signal_fd, &caught, SFD_CLOEXEC | SFD_NONBLOCK);
        if (fd < 0) return -1;
        signal_fd = fd;
        struct entry *entry = entry_for(fd);
        if (!entry) return -1;
        *entry = (struct entry){.kind = ENTRY_SIGNAL, .ident = 0, .interest = EPOLLIN};
        return control(queue, fd, EPOLLIN);
    }
    default: errno = EINVAL; return -1;
    }
}

int holder_remove_write(int queue, int fd) {
    struct entry *entry = entry_for(fd);
    if (!entry || entry->kind != ENTRY_IO) return 0;
    entry->interest &= ~(uint32_t)EPOLLOUT;
    return control(queue, fd, entry->interest);
}

int holder_wait(int queue, struct holder_event *events, int capacity) {
    struct epoll_event received[32];
    int limit = capacity / 2;
    if (limit > 32) limit = 32;
    if (limit < 1) { errno = EINVAL; return -1; }
    int count = epoll_wait(queue, received, limit, -1);
    if (count < 0) return -1;
    int produced = 0;
    for (int index = 0; index < count && produced < capacity - 1; index++) {
        int fd = received[index].data.fd;
        uint32_t ready = received[index].events;
        struct entry *entry = entry_for(fd);
        if (!entry) continue;
        switch (entry->kind) {
        case ENTRY_IO:
            // A hangup or error is read (or written) as end of file, which closes the descriptor.
            if ((entry->interest & EPOLLIN) && (ready & (EPOLLIN | EPOLLHUP | EPOLLERR | EPOLLRDHUP)))
                events[produced++] = (struct holder_event){.ident = entry->ident, .filter = HOLDER_READ};
            if ((entry->interest & EPOLLOUT) && (ready & (EPOLLOUT | EPOLLHUP | EPOLLERR)))
                events[produced++] = (struct holder_event){.ident = entry->ident, .filter = HOLDER_WRITE};
            break;
        case ENTRY_EXIT:
            events[produced++] = (struct holder_event){.ident = entry->ident, .filter = HOLDER_EXIT};
            forget(queue, fd);
            break;
        case ENTRY_TIMER: {
            uint64_t expirations;
            if (read(fd, &expirations, sizeof expirations) == (ssize_t)sizeof expirations)
                events[produced++] = (struct holder_event){.ident = entry->ident, .filter = HOLDER_TIMER};
            forget(queue, fd);
            break;
        }
        case ENTRY_SIGNAL: {
            struct signalfd_siginfo info;
            while (produced < capacity && read(fd, &info, sizeof info) == (ssize_t)sizeof info)
                events[produced++] = (struct holder_event){.ident = info.ssi_signo, .filter = HOLDER_SIGNAL};
            break;
        }
        default: break;
        }
    }
    return produced;
}

#endif
