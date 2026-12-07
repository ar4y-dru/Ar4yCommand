#include <cups/cups.h>
#include <stdio.h>

int main(int argc, char **argv)
{
    if (argc != 2) {
        return 2;
    }

    const char *printer = cupsGetDefault();
    if (printer == NULL) {
        fputs("No default CUPS printer is configured.\n", stderr);
        return 1;
    }
    if (cupsPrintFile(printer, argv[1], "ar4yCommander", 0, NULL) == 0) {
        fprintf(stderr, "%s\n", cupsLastErrorString());
        return 1;
    }
    return 0;
}
