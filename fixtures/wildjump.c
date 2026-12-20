/* wildjump: jumps through a pointer to unmapped memory. volamos must stop at once with a
 * "program counter ran off the end of guest memory" error, under --jit as much as without. */
int main(void)
{
    void (*f)(void) = (void (*)(void))0x7FFF0000UL;
    f();
    return 0;
}
