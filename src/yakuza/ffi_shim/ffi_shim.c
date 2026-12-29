// SPDX-License-Identifier: Apache-2.0
//
// FFI-SHIM: the foreign side of the Phase 16 foreign-function layer
// (.planning/phase-16-plan.md §1.3). This is the smallest C that can
// perform the listed operations in FFI-LIST.txt. It makes no decisions,
// no retries and no policy: every argument is used exactly as the
// contract in src/lib.rt states, every failure is the raw errno value
// returned as a uint32_t (never a trap, a panic or an unwind across the
// boundary, §2.1/§2.2), and output parameters are written only on
// success. It keeps no state between calls: handles and buffers are
// caller-owned (§2.3), and the one mapping KVM_RUN needs is made and
// unmade inside that single call.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <sched.h>
#include <signal.h>
#include <spawn.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

// The layer's version. Its contract (`result == 1`) is the one clause
// the proved side checks the shim against directly.
uint32_t yakuza_ffi_version(void) { return 1; }

// Every operation returns the raw errno value, which is a small
// positive number on Linux; the contracts bound it by 4096.
static uint32_t as_errno(int value) {
  if (value <= 0) {
    return 0;
  }
  return value < 4096 ? (uint32_t)value : (uint32_t)ENOSYS;
}

static uint32_t current_errno(void) { return as_errno(errno); }

// Builds an argv from the layer's wire form: the path is the bytes up
// to the first NUL (the proved side checks it ends in one), and the
// arguments are NUL-terminated strings laid end to end, ended by an
// empty string or by the end of the buffer. Returns NULL on ENOMEM.
static char **build_argv(const uint8_t *path, size_t path_len,
                         const uint8_t *args, size_t args_len,
                         char **path_out) {
  size_t plen = 0;
  while (plen < path_len && path[plen] != '\0') {
    plen++;
  }
  char *path_copy = malloc(plen + 1);
  if (path_copy == NULL) {
    return NULL;
  }
  memcpy(path_copy, path, plen);
  path_copy[plen] = '\0';

  size_t count = 1; // argv[0] is the path.
  for (size_t at = 0; at < args_len && args[at] != '\0';) {
    count++;
    while (at < args_len && args[at] != '\0') {
      at++;
    }
    at++; // The string's NUL, or one past the end.
  }
  char **argv = calloc(count + 1, sizeof(char *));
  if (argv == NULL) {
    free(path_copy);
    return NULL;
  }
  argv[0] = path_copy;
  size_t slot = 1;
  for (size_t at = 0; at < args_len && args[at] != '\0'; slot++) {
    size_t len = 0;
    while (at + len < args_len && args[at + len] != '\0') {
      len++;
    }
    argv[slot] = malloc(len + 1);
    if (argv[slot] == NULL) {
      for (size_t i = 0; i < slot; i++) {
        free(argv[i]);
      }
      free(argv);
      return NULL;
    }
    memcpy(argv[slot], args + at, len);
    argv[slot][len] = '\0';
    at += len + 1;
  }
  *path_out = path_copy;
  return argv;
}

static void free_argv(char **argv) {
  if (argv == NULL) {
    return;
  }
  for (size_t i = 0; argv[i] != NULL; i++) {
    free(argv[i]);
  }
  free(argv);
}

// spawn: one process, no confinement, started by posix_spawn (never by
// a fork that returns into Rattle code, gap G6). The handle returned
// is a pidfd, never a bare pid.
uint32_t yakuza_ffi_spawn(const uint8_t *path, size_t path_len,
                          const uint8_t *args, size_t args_len,
                          int32_t *out_pidfd) {
  char *path_copy = NULL;
  char **argv = build_argv(path, path_len, args, args_len, &path_copy);
  if (argv == NULL) {
    return as_errno(ENOMEM);
  }
  pid_t pid = 0;
  int rc = posix_spawn(&pid, path_copy, NULL, NULL, argv, environ);
  free_argv(argv);
  if (rc != 0) {
    return as_errno(rc);
  }
  long fd = syscall(SYS_pidfd_open, pid, 0);
  if (fd < 0) {
    uint32_t err = current_errno();
    kill(pid, SIGKILL);
    int status = 0;
    waitpid(pid, &status, 0);
    return err;
  }
  *out_pidfd = (int32_t)fd;
  return 0;
}

// The confinement bits, in the order the child applies them. The
// proved side has already refused any other bits.
#define CONFINE_NEWNS 1u
#define CONFINE_NEWNET 2u
#define CONFINE_NEWPID 4u
#define CONFINE_NEWUSER 8u
#define CONFINE_NO_NEW_PRIVS 16u
#define CONFINE_DROP_PRIVS 32u

// What the confinement child does before it execs, in the one audited
// order: no-new-privs, user namespace and its maps, the other
// namespaces, mounts made private, privileges dropped. On failure it
// writes the errno value to the error pipe and exits; it never returns.
// With CONFINE_NEWPID the child forks once more, because a process
// that unshares a PID namespace is not itself in it: the grandchild is
// the namespace's first process and the program, and the child waits
// and forwards its exit status (kind, code or signal, core bit) — the
// one place a status is relayed rather than observed directly, and
// the reason wait on such a handle reports the intermediate's wait.
static void confine_child(int error_pipe, uint32_t flags, char *path_copy,
                          char **argv) {
  int err = 0;
  if (flags & CONFINE_NO_NEW_PRIVS) {
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) {
      err = errno;
      goto fail;
    }
  }
  if (flags & CONFINE_NEWUSER) {
    uid_t uid = getuid();
    gid_t gid = getgid();
    if (unshare(CLONE_NEWUSER) != 0) {
      err = errno;
      goto fail;
    }
    char buf[64];
    int fd = open("/proc/self/setgroups", O_WRONLY);
    if (fd >= 0) {
      ssize_t ignored = write(fd, "deny", 4);
      (void)ignored;
      close(fd);
    }
    int n = snprintf(buf, sizeof(buf), "0 %d 1", (int)uid);
    fd = open("/proc/self/uid_map", O_WRONLY);
    if (fd < 0 || write(fd, buf, (size_t)n) != n) {
      err = fd < 0 ? errno : EIO;
      if (fd >= 0) {
        close(fd);
      }
      goto fail;
    }
    close(fd);
    n = snprintf(buf, sizeof(buf), "0 %d 1", (int)gid);
    fd = open("/proc/self/gid_map", O_WRONLY);
    if (fd < 0 || write(fd, buf, (size_t)n) != n) {
      err = fd < 0 ? errno : EIO;
      if (fd >= 0) {
        close(fd);
      }
      goto fail;
    }
    close(fd);
  }
  {
    int ns_flags = 0;
    if (flags & CONFINE_NEWNS) {
      ns_flags |= CLONE_NEWNS;
    }
    if (flags & CONFINE_NEWNET) {
      ns_flags |= CLONE_NEWNET;
    }
    if (flags & CONFINE_NEWPID) {
      ns_flags |= CLONE_NEWPID;
    }
    if (ns_flags != 0 && unshare(ns_flags) != 0) {
      err = errno;
      goto fail;
    }
  }
  if (flags & CONFINE_NEWNS) {
    if (mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) {
      err = errno;
      goto fail;
    }
  }
  if (flags & CONFINE_DROP_PRIVS) {
    for (unsigned long cap = 0; cap < 64; cap++) {
      prctl(PR_CAPBSET_DROP, cap, 0, 0, 0); // Absent capabilities refuse; that is fine.
    }
    if (getuid() == 0) {
      if (setgid(65534) != 0 || setuid(65534) != 0) {
        err = errno;
        goto fail;
      }
    }
  }
  if (flags & CONFINE_NEWPID) {
    pid_t grandchild = fork();
    if (grandchild < 0) {
      err = errno;
      goto fail;
    }
    if (grandchild > 0) {
      int status = 0;
      while (waitpid(grandchild, &status, 0) < 0) {
        if (errno != EINTR) {
          _exit(127);
        }
      }
      if (WIFEXITED(status)) {
        _exit(WEXITSTATUS(status));
      }
      if (WIFSIGNALED(status)) {
        signal(WTERMSIG(status), SIG_DFL);
        raise(WTERMSIG(status));
        _exit(127);
      }
      _exit(127);
    }
  }
  close(error_pipe);
  execve(path_copy, argv, environ);
  err = errno;
fail: {
  ssize_t ignored = write(error_pipe, &err, sizeof(err));
  (void)ignored;
  _exit(127);
}
}

// confine-and-exec: one container start as one operation, so the
// ordering above cannot be reassembled wrongly by a caller (§1.2(a)).
uint32_t yakuza_ffi_confine_and_exec(const uint8_t *path, size_t path_len,
                                     const uint8_t *args, size_t args_len,
                                     uint32_t flags, int32_t *out_pidfd) {
  char *path_copy = NULL;
  char **argv = build_argv(path, path_len, args, args_len, &path_copy);
  if (argv == NULL) {
    return as_errno(ENOMEM);
  }
  int pipe_fds[2];
  if (pipe2(pipe_fds, O_CLOEXEC) != 0) {
    uint32_t err = current_errno();
    free_argv(argv);
    return err;
  }
  pid_t pid = fork();
  if (pid < 0) {
    uint32_t err = current_errno();
    close(pipe_fds[0]);
    close(pipe_fds[1]);
    free_argv(argv);
    return err;
  }
  if (pid == 0) {
    close(pipe_fds[0]);
    confine_child(pipe_fds[1], flags, path_copy, argv);
    _exit(127); // confine_child never returns.
  }
  close(pipe_fds[1]);
  int child_err = 0;
  size_t got = 0;
  while (got < sizeof(child_err)) {
    ssize_t n = read(pipe_fds[0], (char *)&child_err + got, sizeof(child_err) - got);
    if (n == 0) {
      break;
    }
    if (n < 0) {
      if (errno == EINTR) {
        continue;
      }
      break;
    }
    got += (size_t)n;
  }
  close(pipe_fds[0]);
  free_argv(argv);
  if (got == sizeof(child_err) && child_err != 0) {
    int status = 0;
    waitpid(pid, &status, 0);
    return as_errno(child_err);
  }
  long fd = syscall(SYS_pidfd_open, pid, 0);
  if (fd < 0) {
    uint32_t err = current_errno();
    kill(pid, SIGKILL);
    int status = 0;
    waitpid(pid, &status, 0);
    return err;
  }
  *out_pidfd = (int32_t)fd;
  return 0;
}

// wait: reaps the process a pidfd names and fills the 8-byte exit
// structure ffi's parse_exit decodes (kind, core bit, code or signal).
uint32_t yakuza_ffi_wait(int32_t pidfd, uint8_t *out_status, size_t out_len) {
  if (out_len != 8) {
    return as_errno(EINVAL);
  }
  siginfo_t info;
  memset(&info, 0, sizeof(info));
  if (waitid(P_PIDFD, (id_t)pidfd, &info, WEXITED) != 0) {
    return current_errno();
  }
  memset(out_status, 0, 8);
  if (info.si_code == CLD_EXITED) {
    out_status[0] = 1;
  } else if (info.si_code == CLD_KILLED || info.si_code == CLD_DUMPED) {
    out_status[0] = 2;
    out_status[1] = info.si_code == CLD_DUMPED ? 1 : 0;
  } else {
    return as_errno(EINVAL);
  }
  int code = info.si_status;
  out_status[2] = (uint8_t)((code >> 8) & 0xff);
  out_status[3] = (uint8_t)(code & 0xff);
  return 0;
}

// close: the one listed close for every handle the layer hands out.
// The foreign side closes only descriptors it was told to close; a
// lent descriptor is never closed here (§2.3).
uint32_t yakuza_ffi_close(int32_t fd) {
  if (close(fd) != 0) {
    return current_errno();
  }
  return 0;
}

uint32_t yakuza_ffi_mmap_anon(size_t len, uint32_t prot, uintptr_t *out_addr) {
  void *at = mmap(NULL, len, (int)prot, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (at == MAP_FAILED) {
    return current_errno();
  }
  *out_addr = (uintptr_t)at;
  return 0;
}

// A file mapping is shared, as the tree's shared filesystems and guest
// memory files use it; the mapping is owned by this side until the
// listed munmap (§2.3).
uint32_t yakuza_ffi_mmap_file(int32_t fd, uint64_t offset, size_t len,
                              uint32_t prot, uintptr_t *out_addr) {
  void *at = mmap(NULL, len, (int)prot, MAP_SHARED, fd, (off_t)offset);
  if (at == MAP_FAILED) {
    return current_errno();
  }
  *out_addr = (uintptr_t)at;
  return 0;
}

uint32_t yakuza_ffi_munmap(uintptr_t addr, size_t len) {
  if (munmap((void *)addr, len) != 0) {
    return current_errno();
  }
  return 0;
}

uint32_t yakuza_ffi_mprotect(uintptr_t addr, size_t len, uint32_t prot) {
  if (mprotect((void *)addr, len, (int)prot) != 0) {
    return current_errno();
  }
  return 0;
}

uint32_t yakuza_ffi_kvm_open(int32_t *out_fd) {
  int fd = open("/dev/kvm", O_RDWR | O_CLOEXEC);
  if (fd < 0) {
    return current_errno();
  }
  *out_fd = fd;
  return 0;
}

uint32_t yakuza_ffi_kvm_api_version(int32_t fd, uint32_t *out_version) {
  int version = ioctl(fd, KVM_GET_API_VERSION, 0);
  if (version < 0) {
    return current_errno();
  }
  *out_version = (uint32_t)version;
  return 0;
}

uint32_t yakuza_ffi_kvm_create_vm(int32_t fd, int32_t *out_vmfd) {
  int vmfd = ioctl(fd, KVM_CREATE_VM, (unsigned long)0);
  if (vmfd < 0) {
    return current_errno();
  }
  *out_vmfd = vmfd;
  return 0;
}

uint32_t yakuza_ffi_kvm_create_vcpu(int32_t vmfd, uint32_t vcpu_id,
                                    int32_t *out_cpufd) {
  int cpufd = ioctl(vmfd, KVM_CREATE_VCPU, (unsigned long)vcpu_id);
  if (cpufd < 0) {
    return current_errno();
  }
  *out_cpufd = cpufd;
  return 0;
}

// The region crosses as the 32 fixed bytes ffi documents: slot (u32),
// flags (u32), guest_phys_addr (u64), memory_size (u64),
// userspace_addr (u64), each little-endian as the host reads them.
uint32_t yakuza_ffi_kvm_set_memory_region(int32_t vmfd, const uint8_t *region,
                                          size_t region_len) {
  if (region_len != 32) {
    return as_errno(EINVAL);
  }
  struct kvm_userspace_memory_region parsed;
  memset(&parsed, 0, sizeof(parsed));
  memcpy(&parsed.slot, region, 4);
  memcpy(&parsed.flags, region + 4, 4);
  memcpy(&parsed.guest_phys_addr, region + 8, 8);
  memcpy(&parsed.memory_size, region + 16, 8);
  memcpy(&parsed.userspace_addr, region + 24, 8);
  if (ioctl(vmfd, KVM_SET_USER_MEMORY_REGION, &parsed) != 0) {
    return current_errno();
  }
  return 0;
}

// KVM_RUN as its own operation (§1.2(c)): it does not return like a
// normal call, so its exits are data. The run structure is mapped and
// unmapped inside this call — the shim keeps no state — the ioctl
// runs, and the exit reason crosses as the 4-byte structure ffi's
// parse_kvm_exit decodes. An ioctl failure (for example EINTR when a
// signal arrives) is the returned errno, not an exit.
uint32_t yakuza_ffi_kvm_run(int32_t cpufd, uint8_t *out_exit, size_t out_len) {
  if (out_len != 4) {
    return as_errno(EINVAL);
  }
  int size = ioctl(cpufd, KVM_GET_VCPU_MMAP_SIZE, 0);
  if (size < 0) {
    return current_errno();
  }
  void *run = mmap(NULL, (size_t)size, PROT_READ | PROT_WRITE, MAP_SHARED,
                   cpufd, 0);
  if (run == MAP_FAILED) {
    return current_errno();
  }
  int rc = ioctl(cpufd, KVM_RUN, 0);
  if (rc != 0) {
    uint32_t err = current_errno();
    munmap(run, (size_t)size);
    return err;
  }
  struct kvm_run *kvm_state = (struct kvm_run *)run;
  memset(out_exit, 0, 4);
  out_exit[0] = (uint8_t)kvm_state->exit_reason;
  munmap(run, (size_t)size);
  return 0;
}

uint32_t yakuza_ffi_kvm_irq_line(int32_t vmfd, uint32_t irq, uint32_t level) {
  struct kvm_irq_level parsed;
  memset(&parsed, 0, sizeof(parsed));
  parsed.irq = irq;
  parsed.level = level;
  if (ioctl(vmfd, KVM_IRQ_LINE, &parsed) != 0) {
    return current_errno();
  }
  return 0;
}

// The ioeventfd crosses as 24 fixed bytes: addr (u64), len (u32),
// flags (u32), datamatch (u64), little-endian. The fd itself is the
// eventfd the caller passes separately, never one the shim invents.
uint32_t yakuza_ffi_kvm_ioeventfd(int32_t vmfd, int32_t fd,
                                  const uint8_t *spec, size_t spec_len) {
  if (spec_len != 24) {
    return as_errno(EINVAL);
  }
  struct kvm_ioeventfd parsed;
  memset(&parsed, 0, sizeof(parsed));
  memcpy(&parsed.addr, spec, 8);
  memcpy(&parsed.len, spec + 8, 4);
  memcpy(&parsed.flags, spec + 12, 4);
  memcpy(&parsed.datamatch, spec + 16, 8);
  parsed.fd = fd;
  if (ioctl(vmfd, KVM_IOEVENTFD, &parsed) != 0) {
    return current_errno();
  }
  return 0;
}

uint32_t yakuza_ffi_kvm_irqfd(int32_t vmfd, int32_t fd, uint32_t gsi) {
  struct kvm_irqfd parsed;
  memset(&parsed, 0, sizeof(parsed));
  parsed.fd = fd;
  parsed.gsi = gsi;
  if (ioctl(vmfd, KVM_IRQFD, &parsed) != 0) {
    return current_errno();
  }
  return 0;
}

// SCM_RIGHTS fd passing (§1.2(d), gap G4): the descriptors named in
// fds cross to whoever receives on the socket, as new descriptors
// owned by the receiver. One dummy byte carries the message, as the
// protocol requires a byte beside the ancillary data.
uint32_t yakuza_ffi_send_fds(int32_t sock, const int32_t *fds, size_t fds_len,
                             uint32_t *out_count) {
  if (fds_len == 0 || fds_len > 253) {
    return as_errno(EINVAL);
  }
  char byte = 0;
  struct iovec iov = {.iov_base = &byte, .iov_len = 1};
  size_t control_len = CMSG_SPACE(sizeof(int32_t) * fds_len);
  char *control = malloc(control_len);
  if (control == NULL) {
    return as_errno(ENOMEM);
  }
  struct msghdr msg;
  memset(&msg, 0, sizeof(msg));
  msg.msg_iov = &iov;
  msg.msg_iovlen = 1;
  msg.msg_control = control;
  msg.msg_controllen = control_len;
  struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
  cmsg->cmsg_level = SOL_SOCKET;
  cmsg->cmsg_type = SCM_RIGHTS;
  cmsg->cmsg_len = CMSG_LEN(sizeof(int32_t) * fds_len);
  memcpy(CMSG_DATA(cmsg), fds, sizeof(int32_t) * fds_len);
  ssize_t sent = sendmsg(sock, &msg, 0);
  free(control);
  if (sent < 0) {
    return current_errno();
  }
  *out_count = (uint32_t)fds_len;
  return 0;
}

uint32_t yakuza_ffi_recv_fds(int32_t sock, int32_t *out_fds, size_t out_len,
                             uint32_t *out_count) {
  if (out_len == 0 || out_len > 253) {
    return as_errno(EINVAL);
  }
  char byte = 0;
  struct iovec iov = {.iov_base = &byte, .iov_len = 1};
  size_t control_len = CMSG_SPACE(sizeof(int32_t) * out_len);
  char *control = malloc(control_len);
  if (control == NULL) {
    return as_errno(ENOMEM);
  }
  struct msghdr msg;
  memset(&msg, 0, sizeof(msg));
  msg.msg_iov = &iov;
  msg.msg_iovlen = 1;
  msg.msg_control = control;
  msg.msg_controllen = control_len;
  ssize_t received = recvmsg(sock, &msg, 0);
  if (received < 0) {
    uint32_t err = current_errno();
    free(control);
    return err;
  }
  uint32_t count = 0;
  for (struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg); cmsg != NULL;
       cmsg = CMSG_NXTHDR(&msg, cmsg)) {
    if (cmsg->cmsg_level == SOL_SOCKET && cmsg->cmsg_type == SCM_RIGHTS) {
      size_t n = (cmsg->cmsg_len - CMSG_LEN(0)) / sizeof(int32_t);
      for (size_t i = 0; i < n && count < out_len; i++) {
        int32_t fd = 0;
        memcpy(&fd, (const char *)CMSG_DATA(cmsg) + i * sizeof(int32_t), sizeof(fd));
        out_fds[count++] = fd;
      }
    }
  }
  free(control);
  *out_count = count;
  return 0;
}
