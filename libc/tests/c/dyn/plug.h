/* What `dltest` (DL7) and the modules it loads at run time know of each other. */
#ifndef PLUG_H
#define PLUG_H
extern int plug_value;
extern _Thread_local int plug_tls;
int plug_add(int n);
int plug_bump(void);
int who(void);
int dep_only(void);
#endif
