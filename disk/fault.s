# ============================================================
# fault.s
# A program that crashes on purpose, to show that one buggy program can't
# take the kernel down with it. Run it from the shell; the kernel should
# print a "[proc]  thread killed: ..." line naming the fault, and the
# shell's prompt should come straight back.
#
# Which fault is picked by the first argument byte (the shell passes
# everything after the first space through as argument bytes — see
# disk/shell.s and SYS_SPAWN in src/personality/velora.rs):
#   FAULT.ELF        page fault: write to address 0
#   FAULT.ELF p      the same
#   FAULT.ELF u      invalid opcode: `ud2`
#   FAULT.ELF g      general protection fault: `hlt`, a privileged
#                    instruction ring 3 isn't allowed to run
#   FAULT.ELF d      divide error: divide by zero
# Any other letter prints the usage line and exits normally.
#
# Entry state (src/elf.rs): RDI = args_ptr, RSI = args_len.
# Calling convention (see src/personality/velora.rs): RAX = syscall number in, RDI/
# RSI/RDX = arguments, `int 0x80`.
#   SYS_WRITE = 0  write(fd, buf, len)
#   SYS_EXIT  = 2  exit()
# ============================================================

.section .text
.global _start
_start:
    mov $0x70, %bl              # default: 'p', a page fault
    test %rsi, %rsi
    jz pick
    movb (%rdi), %bl             # first argument byte
pick:
    mov %rbx, %r12               # keep the choice past the syscall below

    mov $0, %rax                 # SYS_WRITE: say what's about to happen
    mov $1, %rdi
    lea banner(%rip), %rsi
    mov $banner_len, %rdx
    int $0x80

    cmp $0x70, %r12b             # 'p'
    je page_fault
    cmp $0x75, %r12b              # 'u'
    je invalid_opcode
    cmp $0x67, %r12b               # 'g'
    je protection_fault
    cmp $0x64, %r12b                # 'd'
    je divide_error

    mov $0, %rax                 # anything else: usage, then exit cleanly
    mov $1, %rdi
    lea usage(%rip), %rsi
    mov $usage_len, %rdx
    int $0x80
    mov $2, %rax                 # SYS_EXIT
    int $0x80

page_fault:
    xor %rax, %rax
    movq $1, (%rax)              # address 0 is never mapped
    jmp still_alive

invalid_opcode:
    ud2
    jmp still_alive

protection_fault:
    hlt                          # CPL 3 may not halt the CPU
    jmp still_alive

divide_error:
    xor %rdx, %rdx
    mov $1, %rax
    xor %rcx, %rcx
    div %rcx                     # 1 / 0
    jmp still_alive

# Only reached if the fault somehow didn't happen.
still_alive:
    mov $0, %rax
    mov $1, %rdi
    lea survived(%rip), %rsi
    mov $survived_len, %rdx
    int $0x80
    mov $2, %rax                 # SYS_EXIT
    int $0x80

.section .rodata
banner:
    .ascii "FAULT.ELF: about to crash on purpose\n"
banner_len = . - banner
usage:
    .ascii "usage: FAULT.ELF [p|u|g|d]  (page fault, invalid opcode, protection fault, divide error)\n"
usage_len = . - usage
survived:
    .ascii "FAULT.ELF: the fault didn't happen?\n"
survived_len = . - survived
