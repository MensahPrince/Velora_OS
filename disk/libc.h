/*
 * libc.h — declarations for the musl C library functions Velora's C test
 * programs use. The programs are linked against the real musl that ships
 * with Rust's x86_64-unknown-linux-musl target (see build.rs), but that
 * target doesn't include musl's headers, and the host's glibc headers
 * don't match musl's ABI. So the few prototypes needed live here.
 */
#ifndef VELORA_LIBC_H
#define VELORA_LIBC_H

typedef unsigned long size_t;
typedef struct _IO_FILE FILE;
#define NULL ((void *)0)

extern FILE *const stdin;
extern FILE *const stdout;
extern FILE *const stderr;

int printf(const char *, ...);
int fprintf(FILE *, const char *, ...);
int puts(const char *);
FILE *fopen(const char *, const char *);
int fclose(FILE *);
char *fgets(char *, int, FILE *);
size_t strlen(const char *);
int getpid(void);
void *malloc(size_t);
void free(void *);
void *memset(void *, int, size_t);
double sqrt(double);

#endif
