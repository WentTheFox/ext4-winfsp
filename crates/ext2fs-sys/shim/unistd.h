/* Minimal <unistd.h> for MSVC.  Maps the POSIX calls libext2fs uses onto
 * the MSVC CRT, which spells most of them with a leading underscore.
 *
 * Deliberately does not pull in <windows.h>: libext2fs uses `struct timeval`
 * (bmap64.h), and winsock.h redefines it without a guard. */
#ifndef EXT2FS_SYS_SHIM_UNISTD_H
#define EXT2FS_SYS_SHIM_UNISTD_H

#include <io.h>
#include <process.h>
#include <stdlib.h>
#include <BaseTsd.h>

#ifndef _SSIZE_T_DEFINED
#define _SSIZE_T_DEFINED
typedef SSIZE_T ssize_t;
#endif

/* Access modes used by access(2). */
#ifndef F_OK
#define F_OK 0
#endif
#ifndef W_OK
#define W_OK 2
#endif
#ifndef R_OK
#define R_OK 4
#endif

#ifndef SEEK_SET
#define SEEK_SET 0
#define SEEK_CUR 1
#define SEEK_END 2
#endif

#define read _read
#define write _write
#define close _close
#define lseek _lseeki64
#define getpid _getpid
#define unlink _unlink
#define access _access
#define isatty _isatty
#define fileno _fileno
#define fsync _commit
#define chsize _chsize_s

/* _sleep() takes milliseconds; it lives in <stdlib.h>. */
#define sleep(sec) _sleep((unsigned)((sec) * 1000u))
#define usleep(usec) _sleep((unsigned)((usec) / 1000u))

/* Implemented in shim/shim.c. */
int ftruncate(int fd, __int64 length);
int pread(int fd, void *buf, unsigned int count, __int64 offset);
int pwrite(int fd, const void *buf, unsigned int count, __int64 offset);
unsigned int getuid(void);
unsigned int geteuid(void);
unsigned int getgid(void);
unsigned int getegid(void);

#endif /* EXT2FS_SYS_SHIM_UNISTD_H */
