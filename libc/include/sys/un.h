#ifndef _OS_SYS_UN_H
#define _OS_SYS_UN_H
typedef unsigned short sa_family_t;
struct sockaddr_un { sa_family_t sun_family; char sun_path[108]; };
#include <stddef.h>
#include <string.h>
#define SUN_LEN(ptr) (offsetof(struct sockaddr_un, sun_path) + strlen((ptr)->sun_path))
#endif
