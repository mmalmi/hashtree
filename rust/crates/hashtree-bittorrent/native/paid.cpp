#include "internal.hpp"
#include <libtorrent/bdecode.hpp>
#include <libtorrent/bitfield.hpp>
#include <libtorrent/entry.hpp>
#include <libtorrent/error_code.hpp>
#include <libtorrent/peer_connection_handle.hpp>
#include <libtorrent/peer_request.hpp>
#include <libtorrent/session_handle.hpp>
#include <libtorrent/settings_pack.hpp>
#include <boost/asio/post.hpp>
#include <algorithm>
#include <atomic>
#include <cstring>
#include <functional>
#include <map>
#include <mutex>
#include <set>
#include <vector>

namespace ht {
namespace {
constexpr int ht_pay_local_ext_id = 17;
constexpr int ht_pay_max_frame = 96 * 1024;
constexpr std::size_t max_auth_pieces_per_peer = 4096;
constexpr std::size_t max_auth_blocks_per_peer = 16384;

void write_be32(char* out, std::uint32_t v) {
    out[0] = static_cast<char>((v >> 24) & 0xff);
    out[1] = static_cast<char>((v >> 16) & 0xff);
    out[2] = static_cast<char>((v >> 8) & 0xff);
    out[3] = static_cast<char>(v & 0xff);
}

struct block_key {
    std::int32_t piece;
    std::int32_t offset;
    std::int32_t length;
    bool operator<(block_key const& o) const {
        if (piece != o.piece) return piece < o.piece;
        if (offset != o.offset) return offset < o.offset;
        return length < o.length;
    }
};

struct peer_availability {
    bool have_all = false;
    std::vector<std::uint8_t> bits;

    void set_bitfield(lt::bitfield const& bf) {
        have_all = false;
        int const n = bf.size();
        bits.assign(std::size_t((n + 7) / 8), 0);
        for (int i = 0; i < n; ++i) {
            if (bf.get_bit(i)) bits[std::size_t(i / 8)] |= std::uint8_t(1u << (i % 8));
        }
    }
    void set_have(std::int32_t p) {
        if (p < 0) return;
        std::size_t const byte = std::size_t(p / 8);
        if (byte >= bits.size()) bits.resize(byte + 1, 0);
        bits[byte] |= std::uint8_t(1u << (p % 8));
    }
    bool has(std::int32_t p) const {
        if (have_all) return p >= 0;
        if (p < 0) return false;
        std::size_t const byte = std::size_t(p / 8);
        return byte < bits.size() && ((bits[byte] >> (p % 8)) & 1u) != 0;
    }
};

struct paid_peer_plugin;
}

struct paid_bridge {
    std::mutex cb_mutex;
    bool cb_alive = true;
    ht_paid_callbacks cb{};

    std::mutex io_mutex;
    bool io_alive = true;
    lt::io_context* io = nullptr;
    std::vector<std::function<void()>> deferred_io;

    std::mutex avail_mutex;
    std::map<std::uint64_t, peer_availability> avail;

    // Accessed strictly on libtorrent's network thread.
    lt::session_handle session_h;
    int granted_unchoke_slots = 0;
    std::map<std::uint64_t, std::weak_ptr<paid_peer_plugin>> active_peers;
    std::atomic<std::uint64_t> next_conn_id{1};

    explicit paid_bridge(ht_paid_callbacks const& callbacks) : cb(callbacks) {}

    bool is_seller() const { return cb.is_seller != 0; }
    bool paying_only() const { return cb.paying_only != 0; }

    void attach_io(lt::io_context* ctx) {
        std::lock_guard<std::mutex> lock(io_mutex);
        if (!io_alive) return;
        io = ctx;
        auto pending = std::move(deferred_io);
        deferred_io.clear();
        for (auto& fn : pending) boost::asio::post(*io, std::move(fn));
    }

    bool post_io(std::function<void()> fn) {
        std::lock_guard<std::mutex> lock(io_mutex);
        if (!io_alive) return false;
        if (!io) {
            deferred_io.push_back(std::move(fn));
            return true;
        }
        boost::asio::post(*io, std::move(fn));
        return true;
    }

    void shutdown() {
        {
            std::lock_guard<std::mutex> lock(io_mutex);
            io_alive = false;
            io = nullptr;
            deferred_io.clear();
        }
        {
            std::lock_guard<std::mutex> lock(cb_mutex);
            cb_alive = false;
        }
    }

    void emit_peer(std::uint64_t conn_id, std::uint8_t ev, std::int32_t arg) {
        std::lock_guard<std::mutex> lock(cb_mutex);
        if (cb_alive && cb.on_peer) cb.on_peer(cb.ctx, conn_id, ev, arg);
    }

    void emit_message(std::uint64_t conn_id, char const* data, std::size_t len) {
        std::lock_guard<std::mutex> lock(cb_mutex);
        if (cb_alive && cb.on_message) cb.on_message(cb.ctx, conn_id, data, len);
    }

    void emit_block(std::uint64_t conn_id, std::int32_t piece, std::int32_t begin,
        char const* data, std::size_t len) {
        std::lock_guard<std::mutex> lock(cb_mutex);
        if (cb_alive && cb.on_block) cb.on_block(cb.ctx, conn_id, piece, begin, data, len);
    }

    void emit_reject(std::uint64_t conn_id, std::int32_t piece, std::int32_t begin, std::int32_t len) {
        std::lock_guard<std::mutex> lock(cb_mutex);
        if (cb_alive && cb.on_reject) cb.on_reject(cb.ctx, conn_id, piece, begin, len);
    }
};

namespace {
struct paid_peer_plugin final : lt::peer_plugin {
    std::shared_ptr<paid_bridge> bridge;
    lt::peer_connection_handle pc;
    std::uint64_t conn_id;
    int remote_ext_id = 0;
    bool ht_pay_reported = false;
    bool supports_fast = false;
    bool gated = false;
    bool has_any_auth = false;
    bool has_unchoke_slot = false;
    bool disconnected = false;
    std::set<std::int32_t> authorized_pieces;
    std::set<block_key> authorized_blocks;
    std::set<block_key> pending_paid_blocks;
    std::vector<block_key> queued_requests;

    paid_peer_plugin(std::shared_ptr<paid_bridge> b, lt::peer_connection_handle p, std::uint64_t id)
        : bridge(std::move(b)), pc(std::move(p)), conn_id(id) {
        // Start every connection on a paid seller gated until either payment
        // arrives or (when paying_only is false) the peer proves it does not
        // negotiate ht_pay.
        gated = bridge->is_seller();
    }

    ~paid_peer_plugin() override { mark_disconnected(); }

    void update_unchoke_limit() {
        if (!bridge->session_h.is_valid()) return;
        lt::settings_pack sp;
        sp.set_int(lt::settings_pack::unchoke_slots_limit, bridge->granted_unchoke_slots);
        bridge->session_h.apply_settings(sp);
    }

    void grant_unchoke_slot() {
        if (disconnected || !bridge->is_seller()) return;
        if (!has_unchoke_slot) {
            has_unchoke_slot = true;
            ++bridge->granted_unchoke_slots;
            update_unchoke_limit();
        }
        std::weak_ptr<paid_bridge> weak_b = bridge;
        auto const id = conn_id;
        bridge->post_io([weak_b, id] {
            auto locked = weak_b.lock();
            if (!locked) return;
            auto it = locked->active_peers.find(id);
            if (it == locked->active_peers.end()) return;
            if (auto peer = it->second.lock()) {
                if (!peer->disconnected && (!peer->gated || peer->has_any_auth))
                    peer->pc.maybe_unchoke_this_peer();
            }
        });
    }

    void mark_disconnected() {
        if (disconnected) return;
        disconnected = true;
        if (has_unchoke_slot) {
            has_unchoke_slot = false;
            if (bridge->granted_unchoke_slots > 0) --bridge->granted_unchoke_slots;
            update_unchoke_limit();
        }
        bridge->active_peers.erase(conn_id);
        {
            std::lock_guard<std::mutex> lock(bridge->avail_mutex);
            bridge->avail.erase(conn_id);
        }
        bridge->emit_peer(conn_id, HT_PAID_EVENT_DISCONNECTED, 0);
    }

    lt::string_view type() const override { return "ht_pay"; }

    void add_handshake(lt::entry& h) override {
        auto& m = h["m"];
        if (m.type() != lt::entry::dictionary_t) m = lt::entry(lt::entry::dictionary_t);
        m["ht_pay"] = ht_pay_local_ext_id;
    }

    bool on_handshake(lt::span<char const> reserved) override {
        if (reserved.size() >= 8) {
            supports_fast = (std::uint8_t(reserved[7]) & 0x04u) != 0;
            bool const supports_bep10 = (std::uint8_t(reserved[5]) & 0x10u) != 0;
            if (!supports_bep10) {
                if (bridge->is_seller() && !bridge->paying_only()) {
                    gated = false;
                    grant_unchoke_slot();
                }
                if (!ht_pay_reported) {
                    ht_pay_reported = true;
                    bridge->emit_peer(conn_id, HT_PAID_EVENT_HT_PAY, 0);
                }
            }
        }
        return true;
    }

    bool on_extension_handshake(lt::bdecode_node const& h) override {
        int id = 0;
        if (h.type() == lt::bdecode_node::dict_t) {
            auto m = h.dict_find_dict("m");
            if (m) {
                auto v = m.dict_find_int_value("ht_pay", 0);
                if (v > 0 && v <= 255) id = int(v);
            }
        }
        remote_ext_id = id;
        if (bridge->is_seller()) {
            if (remote_ext_id != 0) {
                gated = true;
                if (!has_any_auth && !pc.is_choked()) pc.choke_this_peer();
            } else if (!bridge->paying_only()) {
                gated = false;
                grant_unchoke_slot();
            }
        }
        if (!ht_pay_reported) {
            ht_pay_reported = true;
            bridge->emit_peer(conn_id, HT_PAID_EVENT_HT_PAY, remote_ext_id);
        }
        return true;
    }

    bool on_extended(int length, int msg, lt::span<char const> body) override {
        if (msg != ht_pay_local_ext_id) return false;
        if (length < 0 || length > ht_pay_max_frame) {
            pc.disconnect(lt::error_code(boost::system::errc::protocol_error, lt::generic_category()),
                lt::operation_t::bittorrent);
            return true;
        }
        if (int(body.size()) != length) return true;
        bridge->emit_message(conn_id, body.data(), body.size());
        return true;
    }

    bool on_interested() override {
        if (bridge->is_seller() && gated && !has_any_auth) return true;
        return false;
    }

    void sent_unchoke() override {
        if (bridge->is_seller() && gated && !has_any_auth) pc.choke_this_peer();
    }

    bool on_request(lt::peer_request const& r) override {
        if (!bridge->is_seller() || !gated) return false;
        bool const allowed = authorized_pieces.count(std::int32_t(r.piece)) > 0
            || authorized_blocks.count({std::int32_t(r.piece), r.start, r.length}) > 0;
        if (allowed) return false;
        if (supports_fast) {
            char msg[17];
            write_be32(msg + 0, 13);
            msg[4] = 16; // BEP 6 msg_reject_request
            write_be32(msg + 5, std::uint32_t(std::int32_t(r.piece)));
            write_be32(msg + 9, std::uint32_t(r.start));
            write_be32(msg + 13, std::uint32_t(r.length));
            pc.send_buffer(msg, 17);
        }
        return true;
    }

    bool on_piece(lt::peer_request const& r, lt::span<char const> buf) override {
        if (bridge->is_seller()) return false;
        block_key const key{std::int32_t(r.piece), r.start, r.length};
        auto it = pending_paid_blocks.find(key);
        if (it == pending_paid_blocks.end()) return false;
        if (int(buf.size()) != r.length) return true;
        pending_paid_blocks.erase(it);
        bridge->emit_block(conn_id, key.piece, key.offset, buf.data(), buf.size());
        return true;
    }

    bool on_reject(lt::peer_request const& r) override {
        if (bridge->is_seller()) return false;
        block_key const key{std::int32_t(r.piece), r.start, r.length};
        if (pending_paid_blocks.erase(key) > 0) {
            bridge->emit_reject(conn_id, key.piece, key.offset, key.length);
            return true;
        }
        return false;
    }

    bool on_unchoke() override {
        if (!bridge->is_seller() && !queued_requests.empty()) {
            auto reqs = std::move(queued_requests);
            queued_requests.clear();
            for (auto const& b : reqs) {
                if (pending_paid_blocks.count(b) > 0) write_native_request(b);
            }
        }
        bridge->emit_peer(conn_id, HT_PAID_EVENT_UNCHOKE, 1);
        return false;
    }

    bool on_choke() override {
        bridge->emit_peer(conn_id, HT_PAID_EVENT_UNCHOKE, 0);
        return false;
    }

    bool on_bitfield(lt::bitfield const& bf) override {
        {
            std::lock_guard<std::mutex> lock(bridge->avail_mutex);
            bridge->avail[conn_id].set_bitfield(bf);
        }
        bridge->emit_peer(conn_id, HT_PAID_EVENT_AVAILABILITY, -1);
        return false;
    }

    bool on_have_all() override {
        {
            std::lock_guard<std::mutex> lock(bridge->avail_mutex);
            bridge->avail[conn_id].have_all = true;
        }
        bridge->emit_peer(conn_id, HT_PAID_EVENT_AVAILABILITY, -1);
        return false;
    }

    bool on_have(lt::piece_index_t p) override {
        {
            std::lock_guard<std::mutex> lock(bridge->avail_mutex);
            bridge->avail[conn_id].set_have(std::int32_t(p));
        }
        bridge->emit_peer(conn_id, HT_PAID_EVENT_AVAILABILITY, std::int32_t(p));
        return false;
    }

    void on_disconnect(lt::error_code const&) override { mark_disconnected(); }

    void send_ext(std::vector<char> const& payload) {
        if (disconnected || remote_ext_id <= 0 || remote_ext_id > 255) return;
        if (payload.size() > std::size_t(ht_pay_max_frame)) return;
        std::vector<char> wire(6 + payload.size());
        write_be32(wire.data(), std::uint32_t(2 + payload.size()));
        wire[4] = 20; // BEP 10 msg_extended
        wire[5] = static_cast<char>(std::uint8_t(remote_ext_id));
        if (!payload.empty()) std::memcpy(wire.data() + 6, payload.data(), payload.size());
        pc.send_buffer(wire.data(), int(wire.size()));
    }

    void authorize(std::int32_t piece, std::int32_t offset, std::int32_t length, bool whole_piece) {
        if (disconnected || !bridge->is_seller()) return;
        if (whole_piece) {
            if (authorized_pieces.size() < max_auth_pieces_per_peer) authorized_pieces.insert(piece);
        } else {
            if (authorized_blocks.size() < max_auth_blocks_per_peer)
                authorized_blocks.insert({piece, offset, length});
        }
        has_any_auth = true;
        grant_unchoke_slot();
    }

    void write_native_interested() {
        char msg[5] = {0, 0, 0, 1, 2};
        pc.send_buffer(msg, 5);
    }

    void write_native_request(block_key const& b) {
        char msg[17];
        write_be32(msg + 0, 13);
        msg[4] = 6; // BEP 3 msg_request
        write_be32(msg + 5, std::uint32_t(b.piece));
        write_be32(msg + 9, std::uint32_t(b.offset));
        write_be32(msg + 13, std::uint32_t(b.length));
        pc.send_buffer(msg, 17);
    }

    void write_native_cancel(block_key const& b) {
        char msg[17];
        write_be32(msg + 0, 13);
        msg[4] = 8; // BEP 3 msg_cancel
        write_be32(msg + 5, std::uint32_t(b.piece));
        write_be32(msg + 9, std::uint32_t(b.offset));
        write_be32(msg + 13, std::uint32_t(b.length));
        pc.send_buffer(msg, 17);
    }

    void request_blocks(std::vector<block_key> const& blocks) {
        if (disconnected || bridge->is_seller()) return;
        for (auto const& b : blocks) pending_paid_blocks.insert(b);
        if (pc.has_peer_choked()) {
            for (auto const& b : blocks) queued_requests.push_back(b);
            write_native_interested();
        } else {
            for (auto const& b : blocks) write_native_request(b);
        }
    }

    void cancel_blocks(std::int32_t piece) {
        if (disconnected || bridge->is_seller()) return;
        for (auto it = pending_paid_blocks.begin(); it != pending_paid_blocks.end();) {
            if (it->piece == piece) {
                write_native_cancel(*it);
                it = pending_paid_blocks.erase(it);
            } else {
                ++it;
            }
        }
        queued_requests.erase(
            std::remove_if(queued_requests.begin(), queued_requests.end(),
                [piece](block_key const& b) { return b.piece == piece; }),
            queued_requests.end());
    }

    void disconnect_now() {
        if (disconnected) return;
        pc.disconnect(lt::error_code(boost::system::errc::permission_denied, lt::generic_category()),
            lt::operation_t::bittorrent);
    }
};

struct paid_torrent_plugin final : lt::torrent_plugin {
    std::shared_ptr<paid_bridge> bridge;
    explicit paid_torrent_plugin(std::shared_ptr<paid_bridge> b) : bridge(std::move(b)) {}

    std::shared_ptr<lt::peer_plugin> new_connection(lt::peer_connection_handle const& pc) override {
        if (pc.type() != lt::connection_type::bittorrent) return {};
        auto const conn_id = bridge->next_conn_id.fetch_add(1, std::memory_order_relaxed);
        auto peer = std::make_shared<paid_peer_plugin>(bridge, pc, conn_id);
        bridge->active_peers[conn_id] = peer;
        {
            std::lock_guard<std::mutex> lock(bridge->avail_mutex);
            bridge->avail.emplace(conn_id, peer_availability{});
        }
        bridge->emit_peer(conn_id, HT_PAID_EVENT_CONNECTED, pc.is_outgoing() ? 1 : 0);
        return peer;
    }
};

struct paid_session_plugin final : lt::plugin {
    std::shared_ptr<paid_bridge> bridge;
    explicit paid_session_plugin(std::shared_ptr<paid_bridge> b) : bridge(std::move(b)) {}

    void added(lt::session_handle const& sh) override { bridge->session_h = sh; }
    void abort() override { bridge->session_h = {}; }

    std::shared_ptr<lt::torrent_plugin> new_torrent(lt::torrent_handle const&, lt::client_data_t) override {
        return std::make_shared<paid_torrent_plugin>(bridge);
    }
};

struct bridge_handle {
    std::shared_ptr<paid_bridge> bridge;
};
} // namespace

std::shared_ptr<paid_bridge> make_paid_bridge(ht_paid_callbacks const& cb) {
    return std::make_shared<paid_bridge>(cb);
}
void* make_paid_bridge_handle(std::shared_ptr<paid_bridge> b) {
    return new bridge_handle{std::move(b)};
}
std::shared_ptr<lt::plugin> make_paid_session_plugin(std::shared_ptr<paid_bridge> b) {
    return std::make_shared<paid_session_plugin>(std::move(b));
}
void paid_bridge_attach_io(std::shared_ptr<paid_bridge> const& b, lt::io_context* io) {
    if (b) b->attach_io(io);
}
void paid_bridge_shutdown(std::shared_ptr<paid_bridge> const& b) {
    if (b) b->shutdown();
}
bool paid_bridge_is_seller(std::shared_ptr<paid_bridge> const& b) {
    return b && b->is_seller();
}
} // namespace ht

extern "C" {
void ht_paid_bridge_free(void* ptr) { delete static_cast<ht::bridge_handle*>(ptr); }

int ht_paid_send_ext(void* ptr, uint64_t conn_id, char const* data, size_t len) {
    ht::clear_error();
    try {
        if (!ptr || len > std::size_t(ht::ht_pay_max_frame)) throw ht::failure("invalid ht_pay send");
        auto b = static_cast<ht::bridge_handle*>(ptr)->bridge;
        std::vector<char> copy(data, data + len);
        std::weak_ptr<ht::paid_bridge> weak = b;
        bool const ok = b->post_io([weak, conn_id, copy=std::move(copy)] {
            auto locked = weak.lock();
            if (!locked) return;
            auto it = locked->active_peers.find(conn_id);
            if (it == locked->active_peers.end()) return;
            if (auto peer = it->second.lock()) peer->send_ext(copy);
        });
        return ok ? 0 : -1;
    } catch (...) { ht::save_error(); return -1; }
}

int ht_paid_authorize(void* ptr, uint64_t conn_id, int32_t piece, int32_t offset, int32_t length,
    uint8_t whole_piece) {
    ht::clear_error();
    try {
        if (!ptr || piece < 0 || offset < 0 || length <= 0) throw ht::failure("invalid authorization");
        auto b = static_cast<ht::bridge_handle*>(ptr)->bridge;
        std::weak_ptr<ht::paid_bridge> weak = b;
        bool const ok = b->post_io([weak, conn_id, piece, offset, length, whole = whole_piece != 0] {
            auto locked = weak.lock();
            if (!locked) return;
            auto it = locked->active_peers.find(conn_id);
            if (it == locked->active_peers.end()) return;
            if (auto peer = it->second.lock()) peer->authorize(piece, offset, length, whole);
        });
        return ok ? 0 : -1;
    } catch (...) { ht::save_error(); return -1; }
}

int ht_paid_request_blocks(void* ptr, uint64_t conn_id, int32_t piece, int32_t const* offsets,
    int32_t const* lengths, size_t count) {
    ht::clear_error();
    try {
        if (!ptr || piece < 0 || !offsets || !lengths || count == 0 || count > 2048)
            throw ht::failure("invalid block request list");
        auto b = static_cast<ht::bridge_handle*>(ptr)->bridge;
        std::vector<ht::block_key> blocks;
        blocks.reserve(count);
        for (size_t i = 0; i < count; ++i) {
            if (offsets[i] < 0 || lengths[i] <= 0) throw ht::failure("invalid block range");
            blocks.push_back({piece, offsets[i], lengths[i]});
        }
        std::weak_ptr<ht::paid_bridge> weak = b;
        bool const ok = b->post_io([weak, conn_id, blocks=std::move(blocks)] {
            auto locked = weak.lock();
            if (!locked) return;
            auto it = locked->active_peers.find(conn_id);
            if (it == locked->active_peers.end()) return;
            if (auto peer = it->second.lock()) peer->request_blocks(blocks);
        });
        return ok ? 0 : -1;
    } catch (...) { ht::save_error(); return -1; }
}

int ht_paid_cancel_blocks(void* ptr, uint64_t conn_id, int32_t piece) {
    ht::clear_error();
    try {
        if (!ptr || piece < 0) return -1;
        auto b = static_cast<ht::bridge_handle*>(ptr)->bridge;
        std::weak_ptr<ht::paid_bridge> weak = b;
        bool const ok = b->post_io([weak, conn_id, piece] {
            auto locked = weak.lock();
            if (!locked) return;
            auto it = locked->active_peers.find(conn_id);
            if (it == locked->active_peers.end()) return;
            if (auto peer = it->second.lock()) peer->cancel_blocks(piece);
        });
        return ok ? 0 : -1;
    } catch (...) { ht::save_error(); return -1; }
}

int ht_paid_disconnect_peer(void* ptr, uint64_t conn_id) {
    ht::clear_error();
    try {
        if (!ptr) return -1;
        auto b = static_cast<ht::bridge_handle*>(ptr)->bridge;
        std::weak_ptr<ht::paid_bridge> weak = b;
        bool const ok = b->post_io([weak, conn_id] {
            auto locked = weak.lock();
            if (!locked) return;
            auto it = locked->active_peers.find(conn_id);
            if (it == locked->active_peers.end()) return;
            if (auto peer = it->second.lock()) peer->disconnect_now();
        });
        return ok ? 0 : -1;
    } catch (...) { ht::save_error(); return -1; }
}

int ht_paid_peer_has_piece(void* ptr, uint64_t conn_id, int32_t piece) {
    if (!ptr || piece < 0) return 0;
    auto b = static_cast<ht::bridge_handle*>(ptr)->bridge;
    std::lock_guard<std::mutex> lock(b->avail_mutex);
    auto it = b->avail.find(conn_id);
    if (it == b->avail.end()) return 0;
    return it->second.has(piece) ? 1 : 0;
}
}
