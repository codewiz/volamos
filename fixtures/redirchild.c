/* redirchild: a command for testing redirection in System()/Execute()
 * (issue #637). Prints its argument line as "args: ...", then copies its
 * standard input to its standard output, each line prefixed "in: ", and writes
 * "err" to its error stream (Shell redirection of the output must not catch
 * it). Exits with the number of input lines. */
#include <dos/dos.h>
#include <proto/dos.h>
#include <stdio.h>
#include <string.h>

int main(int argc, char **argv)
{
    char line[256];
    int lines = 0, i;

    printf("args:");
    for (i = 1; i < argc; i++)
        printf(" [%s]", argv[i]);
    printf("\n");
    while (fgets(line, sizeof line, stdin)) {
        printf("in: %s", line);
        lines++;
    }
    fprintf(stderr, "err\n");
    return lines;
}
