/*
 * ext2_types.h for the MSVC build.
 *
 * This replaces the file that e2fsprogs' configure generates from
 * ext2_types.h.in.  The generated version hard-codes GCC's `__signed__`
 * spelling, which MSVC does not understand, so we spell the fixed-width
 * types out directly.
 */
#ifndef _EXT2_TYPES_H
#define _EXT2_TYPES_H

#ifndef _LINUX_TYPES_H
#ifndef _BLKID_TYPES_H

typedef unsigned char __u8;
typedef signed char __s8;
typedef unsigned short __u16;
typedef signed short __s16;
typedef unsigned int __u32;
typedef signed int __s32;
typedef unsigned long long __u64;
typedef signed long long __s64;

#define HAVE___U8
#define HAVE___S8
#define HAVE___U16
#define HAVE___S16
#define HAVE___U32
#define HAVE___S32
#define HAVE___U64
#define HAVE___S64

#endif /* _BLKID_TYPES_H */
#endif /* _LINUX_TYPES_H */

#include <stdint.h>

/* endian checking stuff */
#ifndef EXT2_ENDIAN_H_
#define EXT2_ENDIAN_H_

#ifdef __CHECKER__
#ifndef __bitwise
#define __bitwise __attribute__((bitwise))
#endif
#define __force __attribute__((force))
#else
#ifndef __bitwise
#define __bitwise
#endif
#define __force
#endif

typedef __u16 __bitwise __le16;
typedef __u32 __bitwise __le32;
typedef __u64 __bitwise __le64;
typedef __u16 __bitwise __be16;
typedef __u32 __bitwise __be32;
typedef __u64 __bitwise __be64;

#endif /* EXT2_ENDIAN_H_ */

#endif /* _EXT2_TYPES_H */
