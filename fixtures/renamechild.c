/* renamechild: a child process that renames itself with a pointer the runtime does not own,
 * the usual way a task is named (`ln_Name = "static"`), then exits. The exit path used to
 * free that pointer and panic the host when it was not a heap block of its own (#655). */
#include <dos/dostags.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>

static void child(void)
{
    struct Task *me = FindTask(NULL);

    me->tc_Node.ln_Name = "renamed";
}

int main(void)
{
    struct Process *p = CreateNewProcTags(NP_Entry, child, NP_Name, "original", TAG_DONE);

    if (!p)
        return 20;
    Delay(10); /* let the child run and exit */
    printf("done\n");
    return 0;
}
