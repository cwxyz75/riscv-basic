/* `libmiss.so` (DL7): needs `libgone.so`, which is shipped nowhere. */
extern void gone(void);
void miss(void) { gone(); }
