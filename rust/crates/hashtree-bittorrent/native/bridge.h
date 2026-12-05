#pragma once
#include <stddef.h>
#include <stdint.h>

extern "C" {
struct ht_file { char const* path; uint64_t size; };
struct ht_options {
    char const* listen;
    char const* bootstrap;
    uint64_t cache_bytes;
    uint32_t connections, upload_limit, download_limit;
    uint8_t dht, trackers;
};
struct ht_stats {
    uint64_t downloaded, uploaded, cache_bytes;
    uint32_t peers, pieces;
    uint16_t port;
};
typedef int (*ht_read_fn)(void*, uint32_t, uint64_t, uint32_t, char*);
typedef int (*ht_cancel_fn)(void*);

/* Paid BitTorrent BEP 10 ht_pay bridge events (emitted non-blockingly on libtorrent thread). */
enum {
    HT_PAID_EVENT_CONNECTED = 1,
    HT_PAID_EVENT_HT_PAY = 2,
    HT_PAID_EVENT_UNCHOKE = 3,
    HT_PAID_EVENT_AVAILABILITY = 4,
    HT_PAID_EVENT_DISCONNECTED = 5,
};
typedef void (*ht_paid_peer_fn)(void* ctx, uint64_t conn_id, uint8_t event, int32_t arg);
typedef void (*ht_paid_msg_fn)(void* ctx, uint64_t conn_id, char const* data, size_t len);
typedef void (*ht_paid_block_fn)(void* ctx, uint64_t conn_id, int32_t piece, int32_t begin, char const* data, size_t len);
typedef void (*ht_paid_reject_fn)(void* ctx, uint64_t conn_id, int32_t piece, int32_t begin, int32_t len);

struct ht_paid_callbacks {
    void* ctx;
    ht_paid_peer_fn on_peer;
    ht_paid_msg_fn on_message;
    ht_paid_block_fn on_block;
    ht_paid_reject_fn on_reject;
    uint8_t is_seller;
    uint8_t paying_only;
};

char const* ht_error();
int ht_error_kind();
void* ht_meta_parse(char const*, size_t);
void* ht_meta_create(ht_file const*, size_t, int, int, ht_read_fn, void*, ht_cancel_fn, void*);
void ht_meta_free(void*);
size_t ht_meta_size(void const*);
char const* ht_meta_bytes(void const*);
int ht_meta_file_count(void const*);
char const* ht_meta_file_path(void const*, int);
uint64_t ht_meta_file_size(void const*, int);
int ht_meta_file_flags(void const*, int);
int ht_meta_piece_length(void const*);
char const* ht_meta_magnet(void const*);
int ht_meta_has_v1(void const*);
int ht_meta_has_v2(void const*);
int ht_meta_info_hash_v1(void const*, char* out20);
int ht_meta_info_hash_v2(void const*, char* out32);
int ht_meta_num_pieces(void const*);
int ht_meta_piece_size(void const*, int piece);
int ht_meta_piece_size2(void const*, int piece);
int ht_meta_piece_hash_v1(void const*, int piece, char* out20);
int ht_meta_file_root_v2(void const*, int file, char* out32);
uint64_t ht_meta_file_offset(void const*, int file);
size_t ht_meta_file_piece_layer_v2_len(void const*, int file);
int ht_meta_file_piece_layer_v2(void const*, int file, char* out, size_t len);
int ht_meta_v2_block_info(void const*, int piece, int offset, int* file_out, uint64_t* block_index_out, int* block_len_out);

void* ht_session_open(void const*, ht_options const*, ht_file const*, size_t, ht_read_fn, void*);
void* ht_session_open_paid(void const*, ht_options const*, ht_file const*, size_t, ht_read_fn, void*,
    ht_paid_callbacks const*, void** bridge_out);
void* ht_session_magnet(char const*, ht_options const*);
void* ht_session_magnet_paid(char const*, ht_options const*, ht_paid_callbacks const*, void** bridge_out);
void* ht_session_metadata(void*, uint64_t, ht_cancel_fn, void*);
void ht_session_free(void*);
int ht_session_connect(void*, char const*, uint16_t);
int ht_session_read(void*, int, uint64_t, uint32_t, char*, uint64_t, ht_cancel_fn, void*);
int ht_session_has_verified_piece(void*, int32_t piece, char* out, size_t len);
int ht_session_put_verified_piece(void*, int32_t piece, char const* data, size_t len);
int ht_session_fetch_piece(void*, int32_t piece, char* out, size_t len, uint64_t timeout, ht_cancel_fn, void*);
int ht_session_stats(void*, ht_stats*);

void ht_paid_bridge_free(void* bridge);
int ht_paid_send_ext(void* bridge, uint64_t conn_id, char const* data, size_t len);
int ht_paid_authorize(void* bridge, uint64_t conn_id, int32_t piece, int32_t offset, int32_t length, uint8_t whole_piece);
int ht_paid_request_blocks(void* bridge, uint64_t conn_id, int32_t piece, int32_t const* offsets, int32_t const* lengths, size_t count);
int ht_paid_cancel_blocks(void* bridge, uint64_t conn_id, int32_t piece);
int ht_paid_disconnect_peer(void* bridge, uint64_t conn_id);
int ht_paid_peer_has_piece(void* bridge, uint64_t conn_id, int32_t piece);
}
