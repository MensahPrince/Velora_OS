# ============================================================
# shell.s
# Velora OS's first real interactive program: prints a prompt, reads a
# line of typed input, and spawns whatever program name that line names
# (syscall::SYS_SPAWN), waiting for it to finish (SYS_WAIT) before
# prompting again — the piece every earlier demo in this kernel was
# building toward, but none of them actually were: this is the first
# thing here that turns typed input into a *launched program* rather than
# just echoing it back or running one fixed, hardcoded command.
#
# Everything in the line after the first space, if any, is passed through
# to the new program as its argument bytes (SYS_SPAWN's args_ptr/args_len —
# see src/personality/velora.rs) rather than being treated as part of the path. This
# shell doesn't tokenize those bytes into individual arguments itself —
# the new program gets them raw and decides what they mean, the same way
# `disk/greet.s` just prints them back verbatim to prove the plumbing
# works.
#
# Line editing works like a real shell's: Left/Right move the cursor
# within the line, Home/End jump to either end, Backspace deletes the
# character before the cursor, Delete the one under it, and typing in the
# middle of a line inserts there instead of overwriting. Up/Down recall
# previous lines from a small in-memory history (see `history_lines`/
# `history_lens` below), most-recent-first.
#
# To do that, this shell draws the line itself. The kernel normally echoes
# every typed key to the screen on its own (`task::keyboard::print_keypresses`),
# but only ever at the end of what's already there, which is wrong as soon
# as the cursor isn't at the end. So the shell turns that echo off
# (`SYS_SET_ECHO`, like clearing termios ECHO) while it's reading a line,
# and back on just before launching a program, so the program sees the
# normal behavior. Cursor movement uses the ANSI sequences the kernel's VGA
# writer understands (src/vga_buffer.rs): ESC[D, ESC[C, and ESC[K.
#
# Throughout, %r12 is the line's length and %rbp is the cursor's index in
# it (0 ..= %r12), and the on-screen cursor is always kept at that same
# position. `redraw_from_cursor` is the one routine every edit funnels
# through: it rewrites everything from the cursor to the end of the line,
# clears whatever was left past it, then steps back to the cursor.
#
# Known limitations:
#   - Lines are capped at LINE_BUF_SIZE (64) bytes, which with the 2-column
#     prompt always fits on one 80-column screen row. Editing depends on
#     that: the VGA writer's cursor movement never crosses rows.
#   - Pressing Down past the newest recalled entry always clears the line;
#     it doesn't restore whatever you'd been typing before you started
#     browsing, the way a real shell's line editor would.
#   - A lone Escape keypress (not the start of a real sequence) is
#     silently swallowed: there's no timer syscall here to distinguish
#     "Escape, pressed alone" from "Escape, first byte of a sequence
#     whose rest just hasn't arrived yet" the way a real terminal does
#     with a short timeout, so this shell always assumes more bytes are
#     coming and blocks reading them.
#   - Same as a real shell without job control: if the program you run
#     doesn't exit (ECHO.ELF, for instance, loops forever), SYS_WAIT never
#     returns and the prompt doesn't come back — there's no Ctrl+C/SIGINT
#     here to reach for.
#
# Calling convention (see src/personality/velora.rs): RAX = syscall number in, RDI/
# RSI/RDX/RCX = up to four arguments, `int 0x80`, RAX = return value.
# Every register besides RAX is preserved across a syscall, so `%rbx`
# (line buffer address), `%r12` (line length), `%r13` (history browse
# offset), and `%rbp` (cursor index) stay live across every `int 0x80` in
# this file without needing to be reloaded. The subroutines below are real
# `call`/`ret` routines — safe here (unlike the raw shellcode demos in
# src/userspace.rs, which deliberately never push anything) because a
# program loaded through the real ELF loader (src/elf.rs) gets its own
# dedicated stack page, separate from its code/data.
#   SYS_WRITE    = 0  write(fd, buf, len)
#   SYS_READ     = 1  read(fd, buf, len)
#   SYS_SPAWN    = 5  spawn(path, path_len, args_ptr, args_len) -> pid
#   SYS_WAIT     = 6  wait(pid)
#   SYS_SET_ECHO = 7  set_echo(enabled)
# ============================================================

# Defined up here, not next to line_buf, because `.rept` below needs its
# value before the assembler gets that far.
LINE_BUF_SIZE = 64

.section .text
.global _start
_start:
    mov $0, %rax                # SYS_WRITE
    mov $1, %rdi
    lea banner(%rip), %rsi
    mov $banner_len, %rdx
    int $0x80

    lea line_buf(%rip), %rbx

prompt:
    mov $7, %rax                # SYS_SET_ECHO
    xor %rdi, %rdi               # off: this shell draws the line itself
    int $0x80

    mov $0, %rax                # SYS_WRITE
    mov $1, %rdi
    lea prompt_str(%rip), %rsi
    mov $prompt_len, %rdx
    int $0x80

    xor %r12, %r12               # r12 = current line length
    xor %r13, %r13                # r13 = history browse offset (0 = live line)
    xor %rbp, %rbp                 # rbp = cursor index within the line

read_char:
    call read_byte                 # blocks until a byte is available; result in %al

    cmp $0x1B, %al                  # ESC — start of an ANSI escape sequence?
    je handle_escape
    cmp $0x7F, %al                   # Backspace (DEL, as the Linux console sends it)?
    je handle_backspace
    cmp $0x08, %al                    # Ctrl+H: the other traditional backspace
    je handle_backspace
    cmp $0x0A, %al                     # newline (LF)?
    je handle_newline
    cmp $0x0D, %al                      # newline (CR, some layouts use this for Enter)?
    je handle_newline
    cmp $0x20, %al                       # any other control character: ignore it
    jb read_char

    cmp $LINE_BUF_SIZE, %r12            # line buffer full?
    jge read_char                        # ignore extra characters rather than overflow it

    # Insert at the cursor: shift line_buf[rbp .. r12) one place right to
    # open a gap, then drop the new character into it.
    mov %r12, %rcx
.Linsert_shift:
    cmp %rbp, %rcx
    jle .Linsert_shift_done
    movb -1(%rbx, %rcx), %dl
    movb %dl, (%rbx, %rcx)
    dec %rcx
    jmp .Linsert_shift
.Linsert_shift_done:
    movb %al, (%rbx, %rbp)
    inc %r12

    call redraw_from_cursor            # the new character and everything after it
    lea esc_right(%rip), %rsi           # then step past the new character
    mov $esc_seq_len, %rdx
    call write_out
    inc %rbp
    jmp read_char

# Backspace: delete the character *before* the cursor.
handle_backspace:
    test %rbp, %rbp
    jz read_char                    # at the start of the line — nothing to delete
    lea esc_left(%rip), %rsi
    mov $esc_seq_len, %rdx
    call write_out
    dec %rbp
    call delete_at_cursor
    jmp read_char

# Delete: delete the character *under* the cursor.
handle_delete:
    cmp %r12, %rbp
    jge read_char                   # at the end of the line — nothing to delete
    call delete_at_cursor
    jmp read_char

handle_newline:
    lea newline_str(%rip), %rsi       # the kernel isn't echoing Enter for us
    mov $1, %rdx
    call write_out

    test %r12, %r12
    jz prompt                        # empty line — just show the prompt again

    call history_push                 # remember the whole line before splitting it

    # Split on the first space: everything before it is the path, whatever
    # follows (if anything) is passed through to the new program verbatim
    # as its argument bytes — this shell doesn't parse or tokenize them
    # itself, it just hands off where they start and how long they are.
    xor %rax, %rax
.Lfind_space:
    cmp %r12, %rax
    jge .Lfind_space_done            # reached the end — no space in this line
    cmpb $0x20, (%rbx, %rax)
    je .Lfind_space_done
    inc %rax
    jmp .Lfind_space
.Lfind_space_done:

    mov %rax, %r14                    # r14 = path_len
    cmp %r12, %r14
    jge .Lno_args                      # no space found: whole line is the path, no args
    lea 1(%rbx, %r14), %r15             # args_ptr = line_buf + path_len + 1 (skip the space)
    mov %r12, %r8
    sub %r14, %r8
    dec %r8                              # args_len = r12 - path_len - 1
    jmp .Lspawn
.Lno_args:
    xor %r15, %r15
    xor %r8, %r8
.Lspawn:
    mov $7, %rax                      # SYS_SET_ECHO
    mov $1, %rdi                       # back on, for the program we're about to run
    int $0x80                           # (`prompt` turns it off again afterwards)

    mov $5, %rax                      # SYS_SPAWN
    mov %rbx, %rdi                     # path_ptr = line_buf
    mov %r14, %rsi                      # path_len
    mov %r15, %rdx                       # args_ptr
    mov %r8, %rcx                         # args_len
    int $0x80

    cmp $-1, %rax
    je spawn_failed

    mov %rax, %rdi                       # pid -> rdi for wait
    mov $6, %rax                          # SYS_WAIT
    int $0x80
    jmp prompt

spawn_failed:
    mov $0, %rax                           # SYS_WRITE
    mov $1, %rdi
    lea fail_str(%rip), %rsi
    mov $fail_len, %rdx
    int $0x80
    jmp prompt

# Reads exactly one byte from stdin, blocking (via sys_read's own polling
# contract — see the call site) until one is available. Result in %al.
# Clobbers %rax/%rdi/%rsi/%rdx, same as any syscall.
read_byte:
    mov $1, %rax                  # SYS_READ
    xor %rdi, %rdi                 # fd = stdin
    lea char_buf(%rip), %rsi
    mov $1, %rdx
    int $0x80
    test %rax, %rax
    jz read_byte                    # sys_read never blocks — poll until we get one
    movb char_buf(%rip), %al
    ret

# write_out: SYS_WRITE %rdx bytes from %rsi to stdout (nothing if %rdx is
# 0). Clobbers %rax/%rdi.
write_out:
    test %rdx, %rdx
    jz .Lwrite_out_done
    mov $0, %rax                  # SYS_WRITE
    mov $1, %rdi
    int $0x80
.Lwrite_out_done:
    ret

# cursor_left_n: move the on-screen cursor %rcx columns left, without
# erasing anything, by writing %rcx copies of ESC[D from `left_run`.
# Clobbers %rax/%rdx/%rsi/%rdi.
cursor_left_n:
    lea left_run(%rip), %rsi
    lea (%rcx, %rcx, 2), %rdx       # 3 bytes per ESC[D
    jmp write_out

# redraw_from_cursor: rewrite line_buf[rbp .. r12) on screen starting at
# the cursor, erase anything left over past the line's new end (ESC[K),
# then step back so the on-screen cursor sits at %rbp again. Clobbers
# %rax/%rcx/%rdx/%rsi/%rdi.
redraw_from_cursor:
    lea (%rbx, %rbp), %rsi
    mov %r12, %rdx
    sub %rbp, %rdx
    call write_out
    lea esc_erase(%rip), %rsi
    mov $esc_seq_len, %rdx
    call write_out
    mov %r12, %rcx
    sub %rbp, %rcx
    jmp cursor_left_n

# delete_at_cursor: remove line_buf[rbp] by shifting everything after it
# one place left, then redraw from the cursor. Caller guarantees
# %rbp < %r12. Clobbers %rax/%rcx/%rdx/%rsi/%rdi.
delete_at_cursor:
    mov %rbp, %rcx
.Ldelete_shift:
    inc %rcx
    cmp %r12, %rcx
    jge .Ldelete_shift_done
    movb (%rbx, %rcx), %dl
    movb %dl, -1(%rbx, %rcx)
    jmp .Ldelete_shift
.Ldelete_shift_done:
    dec %r12
    jmp redraw_from_cursor

# erase_line: take the on-screen cursor back to the start of the line and
# clear the whole line from there. Leaves %rbp = 0 but doesn't touch
# %r12 or line_buf. Clobbers %rax/%rcx/%rdx/%rsi/%rdi.
erase_line:
    mov %rbp, %rcx
    call cursor_left_n
    xor %rbp, %rbp
    lea esc_erase(%rip), %rsi
    mov $esc_seq_len, %rdx
    jmp write_out

# The kernel sends arrows as ESC [ <letter>, and Home/Insert/Delete/End/
# PageUp/PageDown/F-keys as ESC [ <digits> ~ (task::keyboard's
# `ansi_escape_sequence`). Every byte of a sequence is consumed here, even
# for keys this shell ignores, so none of it leaks into the line.
handle_escape:
    call read_byte
    cmp $0x5B, %al                  # '[' — anything else isn't a sequence this
    jne read_char                    # shell recognizes; drop it (see file header)

    call read_byte                    # the "which key" byte (arrows), or the
                                        # first digit of a longer ESC[n~ code
    cmp $0x41, %al                      # 'A' = Up
    je history_older
    cmp $0x42, %al                       # 'B' = Down
    je history_newer
    cmp $0x43, %al                        # 'C' = Right
    je cursor_right
    cmp $0x44, %al                         # 'D' = Left
    je cursor_left
    cmp $0x48, %al                          # 'H' = Home (the other common encoding)
    je cursor_home
    cmp $0x46, %al                           # 'F' = End (likewise)
    je cursor_end
    cmp $0x30, %al                            # not a digit: some other one-letter
    jb read_char                               # sequence, already fully consumed
    cmp $0x39, %al
    ja read_char

    mov %al, %r8b                     # remember the first digit
    call read_byte
    cmp $0x7E, %al                     # '~' right away: a one-digit code
    jne drain_csi                       # more digits: an F-key, ignored
    cmp $0x31, %r8b                      # ESC[1~ = Home
    je cursor_home
    cmp $0x33, %r8b                       # ESC[3~ = Delete
    je handle_delete
    cmp $0x34, %r8b                        # ESC[4~ = End
    je cursor_end
    jmp read_char                           # Insert/PageUp/PageDown: ignored

drain_csi:
    # Consume through the closing '~' of a code this shell ignores.
    cmp $0x7E, %al                  # '~'
    je read_char
    call read_byte
    jmp drain_csi

cursor_left:
    test %rbp, %rbp
    jz read_char                    # already at the start
    lea esc_left(%rip), %rsi
    mov $esc_seq_len, %rdx
    call write_out
    dec %rbp
    jmp read_char

cursor_right:
    cmp %r12, %rbp
    jge read_char                   # already at the end
    lea esc_right(%rip), %rsi
    mov $esc_seq_len, %rdx
    call write_out
    inc %rbp
    jmp read_char

cursor_home:
    mov %rbp, %rcx
    call cursor_left_n
    xor %rbp, %rbp
    jmp read_char

cursor_end:
    lea (%rbx, %rbp), %rsi          # rewriting the rest of the line moves the
    mov %r12, %rdx                   # cursor over it without changing anything
    sub %rbp, %rdx
    call write_out
    mov %r12, %rbp
    jmp read_char

# Up: browse one entry further back in history (does nothing at the
# oldest stored entry, or if there's no history yet).
history_older:
    mov history_count(%rip), %rax
    test %rax, %rax
    jz read_char
    cmp %rax, %r13                   # already at the oldest entry?
    jge read_char
    inc %r13
    call history_load_into_line
    jmp read_char

# Down: browse one entry back toward the live line (clearing it once
# there, rather than restoring whatever was being typed — see the known
# limitations above). Does nothing if not currently browsing.
history_newer:
    test %r13, %r13
    jz read_char
    dec %r13
    jz history_clear_line
    call history_load_into_line
    jmp read_char

history_clear_line:
    call erase_line
    xor %r12, %r12
    jmp read_char

# Copies history entry "%r13 entries back from newest" (1 = most recent)
# into line_buf, updates %r12 to its length, and redraws the line on
# screen with the cursor at its end. Clobbers %rax/%rcx/%rdx/%rsi/%rdi/%r9.
history_load_into_line:
    call erase_line

    mov history_next(%rip), %rax
    sub %r13, %rax
    and $(HISTORY_CAPACITY - 1), %rax    # slot index, wrapped (capacity is a power of two)

    lea history_lens(%rip), %rdx
    movzbq (%rdx, %rax), %rcx              # %rcx = this entry's length

    mov %rax, %rdx
    imul $LINE_BUF_SIZE, %rdx, %rdx
    lea history_lines(%rip), %r9
    add %rdx, %r9                            # %r9 = pointer to this entry's bytes

    xor %rdx, %rdx
.Lload_copy:
    cmp %rcx, %rdx
    jge .Lload_copy_done
    movb (%r9, %rdx), %al
    movb %al, (%rbx, %rdx)
    inc %rdx
    jmp .Lload_copy
.Lload_copy_done:

    mov %rcx, %r12
    mov %rbx, %rsi                          # write the recalled line
    mov %r12, %rdx
    call write_out
    mov %r12, %rbp                           # cursor at its end
    ret

# Stores line_buf[0 .. %r12) as the newest history entry, overwriting the
# oldest one once history_lines fills up. Clobbers %rax/%rcx/%rdx/%r9.
history_push:
    mov history_next(%rip), %rax
    mov %rax, %rdx
    imul $LINE_BUF_SIZE, %rdx, %rdx
    lea history_lines(%rip), %r9
    add %rdx, %r9                    # %r9 = destination for this entry's bytes

    xor %rcx, %rcx
.Lpush_copy:
    cmp %r12, %rcx
    jge .Lpush_copy_done
    movb (%rbx, %rcx), %dl
    movb %dl, (%r9, %rcx)
    inc %rcx
    jmp .Lpush_copy
.Lpush_copy_done:

    lea history_lens(%rip), %rdx
    movb %r12b, (%rdx, %rax)          # line_buf is capped at LINE_BUF_SIZE (64), fits a byte

    inc %rax
    and $(HISTORY_CAPACITY - 1), %rax
    mov %rax, history_next(%rip)

    mov history_count(%rip), %rax
    cmp $HISTORY_CAPACITY, %rax
    jge .Lpush_done                   # already saturated — oldest entry was just overwritten
    inc %rax
    mov %rax, history_count(%rip)
.Lpush_done:
    ret

.section .rodata
banner:
    .ascii "Velora shell. Programs: ECHO.ELF  GREET.ELF  FAULT.ELF\n"
    .ascii "Arrows/Home/End edit the line, Up/Down recall history.\n"
banner_len = . - banner
prompt_str:
    .ascii "\n> "
prompt_len = . - prompt_str
fail_str:
    .ascii "spawn failed\n"
fail_len = . - fail_str
newline_str:
    .ascii "\n"
# The three ANSI sequences src/vga_buffer.rs understands, each 3 bytes.
esc_seq_len = 3
esc_left:
    .byte 0x1B, '[', 'D'
esc_right:
    .byte 0x1B, '[', 'C'
esc_erase:
    .byte 0x1B, '[', 'K'
# One ESC[D per possible cursor position, so cursor_left_n can move up to a
# whole line_buf's worth left in a single write.
left_run:
    .rept LINE_BUF_SIZE
    .byte 0x1B, '[', 'D'
    .endr

.section .bss
char_buf:
    .byte 0
line_buf:
    .skip LINE_BUF_SIZE

# A small ring buffer of previously submitted lines — see history_push/
# history_load_into_line above. Capacity is a power of two so wrapping
# the write index is a plain AND mask rather than a division.
HISTORY_CAPACITY = 8
history_lines:
    .skip HISTORY_CAPACITY * LINE_BUF_SIZE
history_lens:
    .skip HISTORY_CAPACITY
history_count:
    .quad 0                # entries stored so far, saturating at HISTORY_CAPACITY
history_next:
    .quad 0                # ring-buffer slot the *next* pushed entry will use
