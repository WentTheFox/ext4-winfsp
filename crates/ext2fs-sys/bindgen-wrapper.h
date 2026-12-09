/*
 * Translation unit that `bindgen` parses.  It pulls in every public header of
 * the pieces of e2fsprogs we bind.  See scripts/gen-bindings.sh.
 */
#define HAVE_CONFIG_H 1
#include "ext2fs/ext2fs.h"
#include "ext2fs/ext2_io.h"
#include "et/com_err.h"
