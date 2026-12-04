/*
 * The GL that the X server's GLX links, in the Xvfb build-xvfb.sh builds: Mesa's glapi entry
 * points, with no GL behind them.
 *
 * The server calls GL only for an indirect context, which the DRI driver linked into it,
 * Mesa's dril, never makes; so no context is ever current in it, and every GL call goes to
 * the no-op glapi gives a call made without one. What glapi needs besides is here.
 */

/* What the server hands its dispatch for indirect contexts: the GL entry points by name. */
extern void *_mesa_glapi_get_proc_address(const char *name);

void *glXGetProcAddressARB(const unsigned char *name)
{
    return _mesa_glapi_get_proc_address((const char *)name);
}

/*
 * What glapi's dispatch calls for a function called with no context current. Mesa's GL
 * defines it in main/context.c, with the rest of Mesa: a context's error there, or a line of
 * debug log with none. Here there is never a context.
 */
void _mesa_noop_entrypoint(const char *name)
{
    (void)name;
}
