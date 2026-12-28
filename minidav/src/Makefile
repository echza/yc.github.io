CFLAGS ?= -Os
WARN = -Wall -Wextra -Wshadow -Wno-format-truncation
SMALL = -std=gnu11 -ffunction-sections -fdata-sections

minidav: minidav.c
	$(CC) $(CPPFLAGS) $(SMALL) $(WARN) $(CFLAGS) -o $@ $< $(LDFLAGS) -static-libgcc -Wl,--gc-sections -lcrypt

clean:
	rm -f minidav

.PHONY: clean
