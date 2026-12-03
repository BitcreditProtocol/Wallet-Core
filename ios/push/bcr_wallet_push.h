#ifndef BCR_WALLET_PUSH_H
#define BCR_WALLET_PUSH_H

#include <stddef.h>

char *bcr_push_preview(const unsigned char *secret_keys, size_t secret_keys_len,
                       const unsigned char *gift_wrap_json, size_t gift_wrap_json_len,
                       const char *network);
void bcr_push_preview_free(char *preview_json);

#endif
