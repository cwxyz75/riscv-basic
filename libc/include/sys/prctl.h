#ifndef _OS_SYS_PRCTL_H
#define _OS_SYS_PRCTL_H
/* Process and thread control, Linux's numbers. Only the timer slack is here. */
#define PR_SET_TIMERSLACK 29
#define PR_GET_TIMERSLACK 30
/* PR_SET_TIMERSLACK, ns: the calling thread's timer slack in nanoseconds, with no maximum (a sleep or a timer wait may be late by up to it, so that wakes that are
 * near each other share one interrupt; a thread in the real-time band sleeps with none whatever it has set). 0 sets the slack the thread was made with (its
 * creator's; 50 us for a thread the kernel made). PR_GET_TIMERSLACK returns it. Any other option is EINVAL. Returns a long (Linux's returns an int, so a slack over about
 * 2 s is cut there). */
long prctl(int option, ...);
#endif
