/*
 * Hand-written lib/config.h for building libext2fs on Windows with MSVC.
 *
 * This replaces the config.h that e2fsprogs' `configure` would generate.
 * It deliberately describes a *minimal* Windows environment: anything that
 * is not available is left undefined, and libext2fs falls back to its
 * portable code paths (or to the shims in crates/ext2fs-sys/shim).
 *
 * Keep this file in sync with the list of HAVE_/CONFIG_ knobs actually
 * referenced by lib/ext2fs, lib/et and lib/uuid.
 */
#ifndef EXT2FS_SYS_CONFIG_H
#define EXT2FS_SYS_CONFIG_H

/* ---- standard headers that MSVC has ---------------------------------- */
#define HAVE_STDLIB_H 1
#define HAVE_STRING_H 1
#define HAVE_ERRNO_H 1
#define HAVE_SIGNAL_H 1
#define HAVE_SETJMP_H 1
#define HAVE_MALLOC_H 1
#define HAVE_CTYPE_H 1
#define HAVE_LIMITS_H 1
#define HAVE_INTTYPES_H 1
#define HAVE_STDINT_H 1
#define HAVE_STDARG_H 1
#define HAVE_TIME_H 1
#define HAVE_SYS_TYPES_H 1
#define HAVE_SYS_STAT_H 1
/* #undef HAVE_FCNTL */ /* no fcntl()/FD_CLOEXEC on Windows */
#define HAVE_UNISTD_H 1 /* provided by shim/unistd.h */
#define HAVE_UTIME_H 1  /* provided by shim/utime.h */
#define HAVE_UTIME 1
#define HAVE_SYS_TIME_H 1 /* provided by shim/sys/time.h */
#define HAVE_SYS_MMAN_H 1 /* provided by shim/sys/mman.h */
#define HAVE_SYS_FILE_H 1  /* provided by shim/sys/file.h */
#define HAVE_DIRENT_H 1    /* provided by shim/dirent.h */
#define HAVE_PWD_H 1       /* provided by shim/pwd.h */

/* ---- libc functions MSVC has (possibly under a _name) ---------------- */
#define HAVE_STRDUP 1
#define HAVE_STRNLEN 1
#define HAVE_STRCASECMP 1
#define HAVE_STRNCASECMP 1
#define strcasecmp _stricmp
#define strncasecmp _strnicmp
#define strdup _strdup

#define HAVE_VPRINTF 1
#define HAVE_SNPRINTF 1
#define HAVE_TYPE_SSIZE_T 1
#define HAVE_GET_FILE_SIZE_EX 1
#define HAVE_EXT2_INODE_VERSION 1
#define HAVE_BSWAP_64 1

/* ---- things Windows does not have ------------------------------------ */
/* #undef HAVE_MMAP */
/* #undef HAVE_MEMALIGN */
/* #undef HAVE_POSIX_MEMALIGN */
/* #undef HAVE_VALLOC */
/* #undef HAVE_PREAD */
/* #undef HAVE_PWRITE */
/* #undef HAVE_PREAD64 */
/* #undef HAVE_PWRITE64 */
/* #undef HAVE_LSEEK64 */
/* #undef HAVE_OPEN64 */
/* #undef HAVE_FSTAT64 */
/* #undef HAVE_SYSCONF */
/* #undef HAVE_GETPAGESIZE */
/* #undef HAVE_GETRLIMIT */
/* #undef HAVE_GETDTABLESIZE */
/* #undef HAVE_GETHOSTNAME */
/* #undef HAVE_MREMAP */
/* #undef HAVE_MSYNC */
/* #undef HAVE_GETENTROPY */
/* #undef HAVE_GETRANDOM */
/* #undef HAVE_FALLOCATE */
/* #undef HAVE_EXT2_IOCTLS */
/* #undef HAVE_LINUX_TYPES_H */
/* #undef HAVE_LINUX_FD_H */
/* #undef HAVE_LINUX_LOOP_H */
/* #undef HAVE_LINUX_MAJOR_H */
/* #undef HAVE_LINUX_FALLOC_H */
/* #undef HAVE_MNTENT_H */
/* #undef HAVE_NET_IF_H */
/* #undef HAVE_NET_IF_DL_H */
/* #undef HAVE_NETINET_IN_H */
/* #undef HAVE_SYS_DISK_H */
/* #undef HAVE_SYS_DISKLABEL_H */
/* #undef HAVE_SYS_MKDEV_H */
/* #undef HAVE_SYS_MOUNT_H */
/* #undef HAVE_SYS_SELECT_H */
/* #undef HAVE_SYS_SOCKET_H */
/* #undef HAVE_SYS_SOCKIO_H */
/* #undef HAVE_SYS_SYSMACROS_H */
/* #undef HAVE_SYS_WAIT_H */
/* #undef HAVE_SYS_UN_H */
/* #undef HAVE_SYS_SYSCALL_H */
/* #undef HAVE_SYS_PRCTL_H */
/* #undef HAVE_SYS_RANDOM_H */
/* #undef HAVE_SYS_IOCTL_H */
/* #undef HAVE_PRCTL */
/* #undef HAVE_PTHREAD */
/* #undef HAVE_PTHREAD_H */
/* #undef HAVE_SEMAPHORE_H */
/* #undef HAVE_SEM_INIT */
/* #undef HAVE_TERMIOS_H */
/* #undef HAVE_GETOPT_H */
/* #undef HAVE_OPEN_MEMSTREAM */
/* #undef HAVE_SRANDOM */
/* #undef HAVE_INITSTATE */
/* #undef HAVE_JRAND48 */
/* #undef HAVE_ADD_KEY */
/* #undef HAVE_SECURE_GETENV */
/* #undef HAVE___SECURE_GETENV */
/* #undef HAVE_BACKTRACE */
/* #undef HAVE_CHFLAGS */
/* #undef HAVE_DOPRNT */
/* #undef HAVE_GETMNTINFO */
/* #undef HAVE_SA_LEN */
/* #undef HAVE_SETMNTENT */
/* #undef HAVE_LLSEEK_PROTOTYPE */
/* #undef HAVE_LSEEK64_PROTOTYPE */
/* #undef HAVE_OPTRESET */
/* #undef HAVE___U8 */
/* #undef HAVE___S8 */

/* ---- e2fsprogs configuration ----------------------------------------- */
#define CONFIG_MMP 1
/* #undef CONFIG_TDB */
/* #undef CONFIG_JBD_DEBUG */
/* #undef CONFIG_BLKID_DEBUG */
/* #undef CONFIG_BUILD_FINDFS */
/* #undef CONFIG_DEVELOPER_FEATURES */
/* #undef CONFIG_TESTIO_DEBUG */
/* #undef ENABLE_BMAP_STATS */
/* #undef ENABLE_BMAP_STATS_OPS */
/* #undef ENABLE_NLS */
/* #undef WORDS_BIGENDIAN */

/* ---- compiler / CRT compatibility ------------------------------------ */
/* GCC attributes are sprinkled through the vendored headers.  None of them
 * affect the ABI of the structures we use (the two packed structs have no
 * padding to remove), so they can be compiled away wholesale. */
#ifndef __attribute__
#define __attribute__(x)
#endif
#ifndef __extension__
#define __extension__
#endif
#ifndef __inline__
#define __inline__ inline
#endif
#ifndef __restrict
#define __restrict __restrict
#endif
/* rbtree.h uses __GNUC_PREREQ in an #if without including the GCC guard in
 * compiler.h; newer MSVC rejects an undefined function-like macro there
 * (C7780).  We are not GCC, so every prerequisite is false. */
#ifndef __GNUC_PREREQ
#define __GNUC_PREREQ(maj, min) 0
#endif

#ifndef _SSIZE_T_DEFINED
#define _SSIZE_T_DEFINED
typedef __int64 ssize_t;
#endif

#ifndef _MODE_T_DEFINED
#define _MODE_T_DEFINED
typedef int mode_t;
#endif

/* libext2fs assumes a POSIX libc where `struct timeval` comes in through the
 * usual headers (bmap64.h uses it without including <sys/time.h>).  On
 * Windows nothing defines it unless we ask, so do that here, once. */
#include <sys/time.h>
#include <sys/stat.h>

/* mmp.c and friends test the POSIX S_IS* macros, which MSVC lacks. */
#ifndef S_ISREG
#define S_ISREG(m) (((m) & _S_IFMT) == _S_IFREG)
#endif
#ifndef S_ISDIR
#define S_ISDIR(m) (((m) & _S_IFMT) == _S_IFDIR)
#endif
#ifndef S_ISCHR
#define S_ISCHR(m) (((m) & _S_IFMT) == _S_IFCHR)
#endif
#ifndef S_ISBLK
#define S_ISBLK(m) 0
#endif
#ifndef S_ISFIFO
#define S_ISFIFO(m) 0
#endif
#ifndef S_ISLNK
#define S_ISLNK(m) 0
#endif
#ifndef S_ISSOCK
#define S_ISSOCK(m) 0
#endif

/* e2fsprogs version, used by version.c and a few log messages */
#define E2FSPROGS_VERSION "1.47.4"
#define E2FSPROGS_DATE "2025-01-01"

#endif /* EXT2FS_SYS_CONFIG_H */

