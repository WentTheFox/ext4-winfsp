/* Implementations for the handful of POSIX calls libext2fs expects that the
 * MSVC CRT does not provide under the same name.  Kept in C so the rest of the
 * build can see normal prototypes.
 *
 * Nothing here includes <windows.h>: <sys/time.h> defines `struct timeval`,
 * which winsock.h would then redefine. */
#include <io.h>
#include <errno.h>
#include <stdio.h>
#include <sys/timeb.h>

#include "config.h"
#include "sys/time.h"
#include "ext2fs.h"

/* Layout probes used by crates/ext2fs-sys/tests/layout.rs.  The Rust bindings
 * are generated on Linux, where `long` is 64-bit; these values prove that
 * repr(C) plus c_long/c_ulong reproduces the MSVC layout. */
unsigned long long ext2win_sizeof_filsys(void) { return sizeof(struct struct_ext2_filsys); }
unsigned long long ext2win_sizeof_io_channel(void) { return sizeof(struct struct_io_channel); }
unsigned long long ext2win_sizeof_io_manager(void) { return sizeof(struct struct_io_manager); }
unsigned long long ext2win_sizeof_inode(void) { return sizeof(struct ext2_inode); }
unsigned long long ext2win_sizeof_inode_large(void) { return sizeof(struct ext2_inode_large); }
unsigned long long ext2win_sizeof_super_block(void) { return sizeof(struct ext2_super_block); }
unsigned long long ext2win_sizeof_group_desc(void) { return sizeof(struct ext2_group_desc); }

int gettimeofday(struct timeval *tv, void *tz){
	struct __timeb64 t;

	(void)tz;
	if (!tv) {
		errno = EINVAL;
		return -1;
	}
	_ftime64(&t);
	tv->tv_sec = (long)t.time;
	tv->tv_usec = (long)t.millitm * 1000L;
	return 0;
}

int ftruncate(int fd, __int64 length)
{
	return _chsize_s(fd, length) == 0 ? 0 : -1;
}

int pread(int fd, void *buf, unsigned int count, __int64 offset)
{
	__int64 cur = _lseeki64(fd, 0, SEEK_CUR);
	int ret;

	if (cur < 0)
		return -1;
	if (_lseeki64(fd, offset, SEEK_SET) < 0)
		return -1;
	ret = _read(fd, buf, count);
	_lseeki64(fd, cur, SEEK_SET);
	return ret;
}

int pwrite(int fd, const void *buf, unsigned int count, __int64 offset)
{
	__int64 cur = _lseeki64(fd, 0, SEEK_CUR);
	int ret;

	if (cur < 0)
		return -1;
	if (_lseeki64(fd, offset, SEEK_SET) < 0)
		return -1;
	ret = _write(fd, buf, count);
	_lseeki64(fd, cur, SEEK_SET);
	return ret;
}

/* Windows has no multi-user ids; everything is owned by the process user. */
unsigned int getuid(void) { return 0; }
unsigned int geteuid(void) { return 0; }
unsigned int getgid(void) { return 0; }
unsigned int getegid(void) { return 0; }

/* libext2fs' journal code (compiled from e2fsprogs' debugfs sources) needs
 * libuuid's uuid_is_null(); only this entry point is used, and pulling in
 * lib/uuid/isnull.c would drag in uuidP.h and the rest of the library. */
int uuid_is_null(const unsigned char *uu)
{
	int i;

	for (i = 0; i < 16; i++)
		if (uu[i])
			return 0;
	return 1;
}
