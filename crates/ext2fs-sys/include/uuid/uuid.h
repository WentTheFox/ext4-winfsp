/* Minimal stand-in for e2fsprogs' generated lib/uuid/uuid.h.
 *
 * Only the journal-replay code needs the UUID type, and it calls just
 * uuid_is_null() (provided by shim/shim.c).  Keep this in sync with
 * vendor/e2fsprogs/lib/uuid/uuid.h.in if more entry points are used. */
#ifndef _UUID_UUID_H
#define _UUID_UUID_H

typedef unsigned char uuid_t[16];

int uuid_is_null(const uuid_t uu);
void uuid_unparse(const uuid_t uu, char *out);

#endif /* _UUID_UUID_H */
