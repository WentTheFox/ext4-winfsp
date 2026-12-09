/* Minimal <sys/time.h> for MSVC. */
#ifndef EXT2FS_SYS_SHIM_SYS_TIME_H
#define EXT2FS_SYS_SHIM_SYS_TIME_H

#include <time.h>
#include <sys/types.h>

#ifndef _TIMEVAL_DEFINED
#define _TIMEVAL_DEFINED
struct timeval {
	long tv_sec;
	long tv_usec;
};
#endif

#ifdef __cplusplus
extern "C" {
#endif
int gettimeofday(struct timeval *tv, void *tz);
#ifdef __cplusplus
}
#endif

#endif /* EXT2FS_SYS_SHIM_SYS_TIME_H */
