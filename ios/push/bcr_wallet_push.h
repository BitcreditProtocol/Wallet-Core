#ifndef BCR_WALLET_PUSH_H
#define BCR_WALLET_PUSH_H

#include <stddef.h>

/// Concatenated 32-byte secret keys, the gift wrap JSON and a network name (bitcoin, testnet,
/// testnet4, signet, regtest). Returns {"title","body","specific","kind","amount"} as JSON; free it with
/// bcr_push_preview_free. Never returns an authentic-looking preview for an unverified event.
/// The amount is what the sender claims; only the wallet's reclaim at the mint confirms it.
char *bcr_push_preview(const unsigned char *keys, size_t keys_len,
                       const unsigned char *event, size_t event_len,
                       const char *network);
void bcr_push_preview_free(char *text);

#endif
