CC ?= cc
CFLAGS ?= -O2
CFLAGS += -std=c11 -Wall -Wextra -Werror -Wconversion -Wshadow -pedantic
OUTPUT ?= /tmp/tunnel-uio-test
.PHONY: all
all:
	$(CC) $(CPPFLAGS) $(CFLAGS) tunnel_uio_test.c $(LDFLAGS) -o $(OUTPUT)
