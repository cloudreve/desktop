#include <stdbool.h>
#include <stdint.h>

bool crfp_begin(const char *request_id);
char *crfp_call(const char *request_json);
void crfp_cancel(const char *request_id);
void crfp_end(const char *request_id);
uint64_t crfp_progress(const char *request_id, uint64_t *total);
void crfp_free(char *response);
char *crfp_watch_start(const char *configuration_json);
void crfp_watch_stop(const char *watcher_id);
