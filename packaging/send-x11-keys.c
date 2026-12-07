#include <X11/Xlib.h>
#include <dlfcn.h>
#include <stdio.h>

/* Send physical keycodes so XKB alternate function-key mappings do not add modifiers. */
int main(int argc, char **argv)
{
    KeyCode codes[8];
    int count = argc - 1;
    if (count < 1 || count > 8)
        return 1;

    Display *display = XOpenDisplay(NULL);
    void *xtst = dlopen("libXtst.so.6", RTLD_NOW);
    if (!display || !xtst) {
        fputs("Unable to open the X11 display or XTest library.\n", stderr);
        return 1;
    }

    Bool (*fake_key)(Display *, unsigned int, Bool, unsigned long) =
        dlsym(xtst, "XTestFakeKeyEvent");
    if (!fake_key)
        return 1;

    for (int i = 0; i < count; ++i) {
        codes[i] = XKeysymToKeycode(display, XStringToKeysym(argv[i + 1]));
        if (!codes[i]) {
            fprintf(stderr, "No X11 keycode for %s.\n", argv[i + 1]);
            return 1;
        }
    }

    for (int i = 0; i < count; ++i)
        fake_key(display, codes[i], True, CurrentTime);
    for (int i = count - 1; i >= 0; --i)
        fake_key(display, codes[i], False, CurrentTime);
    XSync(display, False);
    XCloseDisplay(display);
    dlclose(xtst);
    return 0;
}
