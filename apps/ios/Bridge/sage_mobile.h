#ifndef SAGE_MOBILE_H
#define SAGE_MOBILE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define SAGE_MOBILE_EVENT_CAPACITY 24576

typedef struct SageMobileClient SageMobileClient;

// The host supplies an unlocked, protected private app directory.
// Call off the UI thread. Returns NULL on invalid input or storage failure.
SageMobileClient *sage_mobile_open(const uint8_t *path, size_t path_len);

// Pass -1 except for prepare_file. That operation makes a bounded snapshot,
// and the caller keeps the selected descriptor open until it returns.
// Success means the command was queued.
bool sage_mobile_submit(const SageMobileClient *client, const uint8_t *json,
                        size_t len, int fd);

// Returns the number of JSON bytes, 0 for an empty queue, or -1 for failure.
intptr_t sage_mobile_poll(const SageMobileClient *client, uint8_t *output,
                          size_t capacity);

void sage_mobile_stop(const SageMobileClient *client);
void sage_mobile_close(SageMobileClient *client);

#endif
