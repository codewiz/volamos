/* sysredir MODE COMMAND...: runs COMMAND (the rest of the line, joined by
 * spaces) with SystemTagList (MODE sync or async) or Execute (MODE execute),
 * and prints the result. Used to test redirection in the command string
 * (issue #637). */
#include <dos/dos.h>
#include <dos/dostags.h>
#include <proto/dos.h>
#include <stdio.h>
#include <string.h>

int main(int argc, char **argv)
{
    char command[512] = "";
    int i;
    long rc;

    if (argc < 3) {
        printf("usage: sysredir sync|async|execute COMMAND...\n");
        return 20;
    }
    for (i = 2; i < argc; i++) {
        if (i > 2)
            strcat(command, " ");
        strcat(command, argv[i]);
    }
    if (strcmp(argv[1], "execute") == 0) {
        rc = Execute(command, 0, 0);
        printf("execute rc=%ld\n", rc);
    } else if (strcmp(argv[1], "async") == 0) {
        struct TagItem tags[2];

        tags[0].ti_Tag = SYS_Asynch;
        tags[0].ti_Data = 1;
        tags[1].ti_Tag = TAG_END;
        tags[1].ti_Data = 0;
        rc = SystemTagList(command, tags);
        printf("async rc=%ld\n", rc);
        if (rc != 0)
            printf("IoErr %ld\n", (long)IoErr());
        Delay(50);
    } else {
        rc = SystemTagList(command, NULL);
        printf("sync rc=%ld\n", rc);
        if (rc < 0)
            printf("IoErr %ld\n", (long)IoErr());
    }
    return 0;
}
