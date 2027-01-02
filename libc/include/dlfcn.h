/* <dlfcn.h>: loading shared objects while a program runs (DL7). It works in a dynamic program (one whose interpreter is `libos.so`); in a static
 * one every `dlopen` fails and `dlerror` says why.
 *
 * - A name with a `/` is a file, opened in the program's own namespace; a bare name is asked of the program's loader service, which its starter
 *   chose. The program is never given more than those serve it.
 * - Every relocation is made at the load: `RTLD_LAZY` is `RTLD_NOW`.
 * - **`dlclose` never unloads.** It counts, and answers 0; the object stays mapped for the life of the process, and its destructors run at
 *   `exit`.
 */
#ifndef _DLFCN_H
#define _DLFCN_H

#ifdef __cplusplus
extern "C" {
#endif

#define RTLD_LAZY 1
#define RTLD_NOW 2
#define RTLD_NOLOAD 4
#define RTLD_NODELETE 4096
#define RTLD_GLOBAL 256
#define RTLD_LOCAL 0

#define RTLD_DEFAULT ((void *)0)
#define RTLD_NEXT ((void *)-1)

typedef struct {
    const char *dli_fname; /* the object that holds the address */
    void *dli_fbase;       /* where its link address 0 is */
    const char *dli_sname; /* the exported symbol at or below the address, or NULL */
    void *dli_saddr;       /* its address */
} Dl_info;

void *dlopen(const char *name, int flags);
int dlclose(void *handle);
void *dlsym(void *__restrict handle, const char *__restrict name);
void *dlvsym(void *__restrict handle, const char *__restrict name, const char *__restrict version);
char *dlerror(void);
int dladdr(const void *addr, Dl_info *info);

#ifdef __cplusplus
}
#endif

#endif
