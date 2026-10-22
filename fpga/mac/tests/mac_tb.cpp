// RGMII-level test of the Tunnel PL MAC with the unmodified network adapters.
// Time is in femtoseconds. Four clocks: system 125 MHz, TXC (system + 2 ns),
// PHY RXC (independent period and phase) and the RX data change points 2 ns
// before each RXC edge (PHY RX internal delay, centre-aligned data).
// The PTP timeline is injected on the system clock: the value presented
// before system edge k is base + k * increment (pre-edge reading convention).
// All expectations come from this file: CRC-32, IPv4/UDP/PTP frames and the
// documented timestamp pipeline. See ../README.md.
#include "Vtunnel_mac_test.h"
#include "verilated.h"

#include <algorithm>
#include <cinttypes>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <functional>
#include <limits>
#include <map>
#include <stdexcept>
#include <string>
#include <vector>

namespace {

using u128 = unsigned __int128;
using i128 = __int128;
using Bytes = std::vector<uint8_t>;

constexpr int64_t FS_PER_NS = 1000000;
constexpr int64_t SYS_PERIOD = 8 * FS_PER_NS;
constexpr int64_t SYS_PHASE = 3 * FS_PER_NS;
#ifndef TEST_TXC_SHIFT_NS
#error "TEST_TXC_SHIFT_NS must match the tunnel_mac TXC_SHIFT_NS build parameter"
#endif
// TXC is TXC_SHIFT_NS after the data launch edge: 2 for a PHY without TX delay,
// 0 for a PHY with TX delay on (DP83867 on Qubit 2).
constexpr int64_t TXC_SHIFT = TEST_TXC_SHIFT_NS * FS_PER_NS;
constexpr int64_t RX_DATA_LEAD = 2 * FS_PER_NS;
constexpr int64_t NEVER = std::numeric_limits<int64_t>::max();
constexpr int RX_PIPELINE_NS = 52;
constexpr int TX_PIPELINE_NS = 8 + TEST_TXC_SHIFT_NS;
constexpr int TS_DEPTH = 4;
constexpr u128 Q32 = static_cast<u128>(1) << 32;
constexpr uint64_t NS_PER_SECOND = 1000000000ULL;
constexpr uint32_t OKAY = 0, SLVERR = 2;
constexpr uint16_t MEDIA_PORT = 5004;
constexpr uint32_t EPOCH = 7;
constexpr uint64_t TIMELINE = 3;

struct Fail : std::runtime_error {
    using std::runtime_error::runtime_error;
};

[[noreturn]] void fail(const std::string& message) { throw Fail(message); }
void check(bool condition, const std::string& message) {
    if (!condition) fail(message);
}

std::string hex(const Bytes& bytes, size_t limit = 24) {
    std::string out;
    char text[4];
    for (size_t i = 0; i < bytes.size() && i < limit; ++i) {
        std::snprintf(text, sizeof text, "%02x", bytes[i]);
        out += text;
    }
    if (bytes.size() > limit) out += "...";
    return out;
}

// ---- Independent frame construction ----
uint32_t crc32(const Bytes& bytes, size_t begin = 0, size_t end = SIZE_MAX) {
    uint32_t crc = 0xffffffffU;
    end = std::min(end, bytes.size());
    for (size_t i = begin; i < end; ++i) {
        crc ^= bytes[i];
        for (int bit = 0; bit < 8; ++bit) crc = (crc >> 1) ^ ((crc & 1U) ? 0xedb88320U : 0U);
    }
    return ~crc;
}

Bytes with_fcs(Bytes frame) {
    const uint32_t crc = crc32(frame);
    for (int i = 0; i < 4; ++i) frame.push_back(static_cast<uint8_t>(crc >> (8 * i)));
    return frame;
}

void put16(Bytes& bytes, uint16_t value) {
    bytes.push_back(static_cast<uint8_t>(value >> 8));
    bytes.push_back(static_cast<uint8_t>(value));
}
void put32(Bytes& bytes, uint32_t value) {
    put16(bytes, static_cast<uint16_t>(value >> 16));
    put16(bytes, static_cast<uint16_t>(value));
}
void put_mac(Bytes& bytes, uint64_t mac) {
    for (int i = 5; i >= 0; --i) bytes.push_back(static_cast<uint8_t>(mac >> (8 * i)));
}

uint16_t ones_sum(const Bytes& bytes, size_t begin, size_t end, uint32_t sum = 0) {
    for (size_t i = begin; i < end; i += 2) {
        const uint32_t high = bytes[i];
        const uint32_t low = i + 1 < end ? bytes[i + 1] : 0;
        sum += (high << 8) | low;
    }
    while (sum >> 16) sum = (sum & 0xffffU) + (sum >> 16);
    return static_cast<uint16_t>(sum);
}

struct Udp {
    uint64_t dst_mac = 0, src_mac = 0;
    uint32_t src_ip = 0, dst_ip = 0;
    uint16_t src_port = 0, dst_port = 0, id = 0;
    uint8_t dscp = 0, ttl = 64, protocol = 17;
    uint16_t flags = 0x4000;
    int vlan = -1;
    uint8_t ihl = 5;
};

// Ethernet + IPv4 + UDP with correct header and UDP checksums, padded to 60.
Bytes udp_frame(const Udp& u, const Bytes& payload) {
    Bytes f;
    put_mac(f, u.dst_mac);
    put_mac(f, u.src_mac);
    if (u.vlan >= 0) {
        put16(f, 0x8100);
        put16(f, static_cast<uint16_t>(u.vlan));
    }
    put16(f, 0x0800);
    const size_t ip = f.size();
    const size_t options = (u.ihl - 5U) * 4U;
    f.push_back(static_cast<uint8_t>(0x40 | u.ihl));
    f.push_back(static_cast<uint8_t>(u.dscp << 2));
    put16(f, static_cast<uint16_t>(20 + options + 8 + payload.size()));
    put16(f, u.id);
    put16(f, u.flags);
    f.push_back(u.ttl);
    f.push_back(u.protocol);
    put16(f, 0);
    put32(f, u.src_ip);
    put32(f, u.dst_ip);
    for (size_t i = 0; i < options; ++i) f.push_back(1);
    const uint16_t ip_sum = static_cast<uint16_t>(~ones_sum(f, ip, f.size()));
    f[ip + 10] = static_cast<uint8_t>(ip_sum >> 8);
    f[ip + 11] = static_cast<uint8_t>(ip_sum);
    const size_t udp = f.size();
    put16(f, u.src_port);
    put16(f, u.dst_port);
    put16(f, static_cast<uint16_t>(8 + payload.size()));
    put16(f, 0);
    f.insert(f.end(), payload.begin(), payload.end());
    uint32_t pseudo = (u.src_ip >> 16) + (u.src_ip & 0xffffU) + (u.dst_ip >> 16) +
                      (u.dst_ip & 0xffffU) + u.protocol + static_cast<uint32_t>(8 + payload.size());
    uint16_t udp_sum = static_cast<uint16_t>(~ones_sum(f, udp, f.size(), pseudo));
    if (udp_sum == 0) udp_sum = 0xffff;
    f[udp + 6] = static_cast<uint8_t>(udp_sum >> 8);
    f[udp + 7] = static_cast<uint8_t>(udp_sum);
    while (f.size() < 60) f.push_back(0);
    return f;
}

Bytes raw_frame(uint64_t dst, uint64_t src, uint16_t type, size_t length, uint8_t seed) {
    Bytes f;
    put_mac(f, dst);
    put_mac(f, src);
    put16(f, type);
    for (size_t i = f.size(); i < length; ++i) f.push_back(static_cast<uint8_t>(seed + i * 7));
    return f;
}

struct Ptp {
    uint8_t type = 0, version = 2;
    uint16_t sequence = 0;
    uint64_t clock = 0;
    uint16_t port = 1;
};

// PTPv2 header (spec 02 section 4: domain 84, sdoId 0) and a 10-byte body.
Bytes ptp_message(const Ptp& p) {
    Bytes m;
    m.push_back(p.type & 0x0f);
    m.push_back(static_cast<uint8_t>(0x10 | p.version));
    put16(m, 44);
    m.push_back(84);
    m.push_back(0);
    put16(m, 0);
    for (int i = 0; i < 8 + 4; ++i) m.push_back(0);
    for (int i = 7; i >= 0; --i) m.push_back(static_cast<uint8_t>(p.clock >> (8 * i)));
    put16(m, p.port);
    put16(m, p.sequence);
    m.push_back(p.type == 0 ? 0 : 1);
    m.push_back(0xfd);
    for (int i = 0; i < 10; ++i) m.push_back(0);
    return m;
}

// ---- PTP timeline model: Q32 nanoseconds ----
struct Timeline {
    u128 base = 0;
    u128 increment = static_cast<u128>(8) << 32;
    u128 at_edge(int64_t k) const { return base + static_cast<u128>(k) * increment; }
    u128 at_time(int64_t fs) const {
        const i128 offset = static_cast<i128>(fs - SYS_PHASE);
        return static_cast<u128>(static_cast<i128>(base) + offset * static_cast<i128>(increment) / SYS_PERIOD);
    }
};

struct Stamp {
    uint64_t seconds = 0;
    uint32_t nanoseconds = 0, fraction = 0;
    bool operator==(const Stamp&) const = default;
};
Stamp split(u128 q32) {
    const u128 ns = q32 >> 32;
    return {static_cast<uint64_t>(ns / NS_PER_SECOND), static_cast<uint32_t>(ns % NS_PER_SECOND),
            static_cast<uint32_t>(q32)};
}
std::string text(const Stamp& s) {
    char out[64];
    std::snprintf(out, sizeof out, "%" PRIu64 ".%09u+%08x", s.seconds, s.nanoseconds, s.fraction);
    return out;
}
int64_t error_fs(u128 actual, u128 ideal) {
    const i128 diff = static_cast<i128>(actual) - static_cast<i128>(ideal);
    return static_cast<int64_t>(diff * FS_PER_NS / static_cast<i128>(Q32));
}

struct Record {
    Stamp stamp;
    bool valid = false;
    uint64_t cookie = 0, identity_clock = 0, timeline = 0;
    uint16_t sequence = 0, identity_port = 0;
    uint8_t type = 0;
    bool path = false;
    uint32_t epoch = 0;
};
uint64_t bits(const uint32_t* words, int low, int width) {
    uint64_t value = 0;
    for (int i = 0; i < width; ++i) {
        const int b = low + i;
        value |= static_cast<uint64_t>((words[b / 32] >> (b % 32)) & 1U) << i;
    }
    return value;
}
Record decode(const uint32_t* w) {
    Record r;
    r.stamp = {bits(w, 64, 48), static_cast<uint32_t>(bits(w, 32, 32)), static_cast<uint32_t>(bits(w, 0, 32))};
    r.valid = bits(w, 112, 1) != 0;
    r.cookie = bits(w, 113, 64);
    r.sequence = static_cast<uint16_t>(bits(w, 177, 16));
    r.type = static_cast<uint8_t>(bits(w, 193, 4));
    r.path = bits(w, 197, 1) != 0;
    r.identity_port = static_cast<uint16_t>(bits(w, 198, 16));
    r.identity_clock = bits(w, 214, 64);
    r.epoch = static_cast<uint32_t>(bits(w, 278, 32));
    r.timeline = bits(w, 310, 64);
    return r;
}

struct Symbol {
    uint8_t data = 0;
    bool dv = false, er = false;
    int tag = -1;
};

struct TxFrame {
    Bytes data;      // destination MAC through the last byte before FCS
    bool error = false, fcs_ok = false, preamble_ok = false;
    int64_t t_ref = 0;  // TXC rising edge carrying the first nibble after SFD
    int64_t gap_before = 0;
};

struct Counters {
    uint32_t rx_good = 0, rx_fcs = 0, rx_phy = 0, rx_runt = 0, rx_oversize = 0, rx_preamble = 0;
    uint32_t rx_overflow = 0, rx_media = 0, rx_ps = 0, rx_ps_drop = 0, rx_events = 0;
    uint32_t tx_frames = 0, tx_media = 0, tx_ps = 0, tx_abort = 0, tx_ps_drop = 0, tx_events = 0;
};

struct RxInfo {
    int64_t t_pin = -1, rx_period = 0;
    int latency_ns = 0;
};

class Bench {
public:
    explicit Bench(const std::string& mutation) : mutation_(mutation) {
        m_ = new Vtunnel_mac_test;
        m_->ptp_epoch = EPOCH;
        m_->ptp_timeline = TIMELINE;
        m_->ptp_time_valid = 1;
        drive_time(0);
        m_->eval();
    }
    ~Bench() { delete m_; }
    Bench(const Bench&) = delete;
    Bench& operator=(const Bench&) = delete;

    Vtunnel_mac_test* m_;
    Timeline timeline;
    Counters expect;
    int64_t rx_period = SYS_PERIOD;
    std::string mutation_;

    // Observed streams.
    std::deque<Bytes> ps_frames;
    Bytes ps_partial;
    std::deque<TxFrame> tx_frames;
    struct Payload { uint32_t id; uint64_t arrival_low; uint32_t arrival_high; };
    std::deque<Payload> payloads;
    std::vector<int> net_rx_rejects;
    std::map<int, RxInfo> rx_info;
    int64_t min_tx_gap = NEVER;
    uint64_t checked_cycles = 0, rx_symbols = 0;

    // Drivers.
    std::deque<Symbol> rx_queue;
    std::deque<Bytes> ps_tx_queue;
    size_t ps_tx_offset = 0;
    int rx_ready_mode = 1;  // 1 ready, 0 held low, 2 stall pattern
    bool flush_request = false, step_request = false;
    int64_t sys_edge = 0;

    int64_t now() const { return now_; }

    // Re-base the injected timeline between scenarios so that the next second
    // boundary is `ahead_ns` after the next system edge (fraction kept).
    void place_second_boundary(uint64_t ahead_ns) {
        const u128 next = timeline.at_edge(sys_edge + 1);
        const u128 seconds = (next >> 32) / NS_PER_SECOND + 1;
        const u128 target = ((seconds * NS_PER_SECOND - ahead_ns) << 32) | (next & 0xffffffffU);
        timeline.base = target - static_cast<u128>(sys_edge + 1) * timeline.increment;
    }

    void reset() {
        m_->rst = 1;
        for (int i = 0; i < 8; ++i) cycle();
        m_->rst = 0;
        cycle();
        expect = {};
        frame_number_ = 0;
    }

    // ---- Clock engine ----
    void step() {
        const int64_t t = std::min({t_sys_rise_, t_sys_fall_, t_txc_rise_, t_txc_fall_, t_rx_rise_,
                                    t_rx_fall_, t_rx_data_rise_, t_rx_data_fall_});
        now_ = t;
        if (t_rx_data_rise_ == t) {
            current_ = Symbol{};
            if (!rx_queue.empty()) {
                current_ = rx_queue.front();
                rx_queue.pop_front();
                ++rx_symbols;
            }
            m_->rgmii_rxd = current_.data & 0x0f;
            m_->rgmii_rx_ctl = current_.dv;
            t_rx_data_rise_ = NEVER;
        }
        if (t_rx_data_fall_ == t) {
            m_->rgmii_rxd = current_.data >> 4;
            m_->rgmii_rx_ctl = current_.dv ^ current_.er;
            t_rx_data_fall_ = NEVER;
        }
        const bool sys_rise = t_sys_rise_ == t;
        if (sys_rise) before_edge();
        if (sys_rise) { m_->clk = 1; t_sys_rise_ += SYS_PERIOD; }
        if (t_sys_fall_ == t) { m_->clk = 0; t_sys_fall_ += SYS_PERIOD; }
        const bool txc_rise = t_txc_rise_ == t, txc_fall = t_txc_fall_ == t;
        if (txc_rise) { m_->txc_clk = 1; t_txc_rise_ += SYS_PERIOD; }
        if (txc_fall) { m_->txc_clk = 0; t_txc_fall_ += SYS_PERIOD; }
        const bool rx_rise = t_rx_rise_ == t;
        if (rx_rise) {
            m_->rgmii_rxc = 1;
            t_rx_fall_ = t + rx_period / 2;
            t_rx_rise_ = t + rx_period;
            t_rx_data_fall_ = t_rx_fall_ - RX_DATA_LEAD;
            t_rx_data_rise_ = t_rx_rise_ - RX_DATA_LEAD;
            if (current_.tag >= 0) {
                rx_info[current_.tag].t_pin = t;
                rx_info[current_.tag].rx_period = rx_period;
            }
        }
        if (t_rx_fall_ == t) { m_->rgmii_rxc = 0; t_rx_fall_ = NEVER; }
        m_->eval();
        if (sys_rise) after_edge();
        if (txc_rise) txc_edge(true);
        if (txc_fall) txc_edge(false);
    }

    void cycle() {
        const int64_t edge = sys_edge;
        while (sys_edge == edge) step();
    }
    void cycles(int n) { for (int i = 0; i < n; ++i) cycle(); }

    // Run until the PHY and PS TX queues are empty and every output has been
    // idle (no transfers) for `quiet` system cycles.
    void settle(int quiet = 400) {
        int guard = 0, idle = 0;
        while (idle < quiet) {
            cycle();
            const bool busy = !rx_queue.empty() || !ps_tx_queue.empty() ||
                              (m_->m_axis_rx_tvalid && m_->m_axis_rx_tready) || m_->rgmii_tx_ctl ||
                              m_->payload_valid;
            idle = busy ? 0 : idle + 1;
            check(++guard < 5000000, "settle timeout");
        }
    }

    // ---- AXI4-Lite ----
    uint32_t read(uint32_t address, uint32_t expect_resp = OKAY) {
        m_->s_axi_araddr = address;
        m_->s_axi_arvalid = 1;
        m_->eval();
        for (bool done = false; !done;) {
            done = m_->s_axi_arready;
            cycle();
        }
        m_->s_axi_arvalid = 0;
        m_->s_axi_rready = 1;
        m_->eval();
        uint32_t data = 0, resp = 0;
        for (bool done = false; !done;) {
            done = m_->s_axi_rvalid;
            data = m_->s_axi_rdata;
            resp = m_->s_axi_rresp;
            cycle();
        }
        m_->s_axi_rready = 0;
        check(resp == expect_resp, "AXI read response mismatch at 0x" + std::to_string(address));
        return data;
    }
    void write(uint32_t address, uint32_t data, uint32_t expect_resp = OKAY, uint32_t strobe = 0xf) {
        m_->s_axi_awaddr = address;
        m_->s_axi_awvalid = 1;
        m_->s_axi_wdata = data;
        m_->s_axi_wstrb = strobe;
        m_->s_axi_wvalid = 1;
        m_->eval();
        bool aw = false, w = false;
        while (!aw || !w) {
            const bool take_aw = m_->s_axi_awvalid && m_->s_axi_awready;
            const bool take_w = m_->s_axi_wvalid && m_->s_axi_wready;
            cycle();
            if (take_aw) { aw = true; m_->s_axi_awvalid = 0; }
            if (take_w) { w = true; m_->s_axi_wvalid = 0; }
            m_->eval();
        }
        m_->s_axi_bready = 1;
        m_->eval();
        uint32_t resp = 0;
        for (bool done = false; !done;) {
            done = m_->s_axi_bvalid;
            resp = m_->s_axi_bresp;
            cycle();
        }
        m_->s_axi_bready = 0;
        check(resp == expect_resp, "AXI write response mismatch at 0x" + std::to_string(address));
        ++axi_writes;
    }
    uint64_t axi_writes = 0;

    // Pop with a write, and issue a read after AW/W are accepted but before
    // the write response. The read must observe the write (the new head).
    uint32_t pop_then_read(uint32_t pop_address, uint32_t read_address) {
        m_->s_axi_awaddr = pop_address;
        m_->s_axi_awvalid = 1;
        m_->s_axi_wdata = 1;
        m_->s_axi_wstrb = 0xf;
        m_->s_axi_wvalid = 1;
        m_->eval();
        for (bool aw = false, w = false; !aw || !w;) {
            const bool take_aw = m_->s_axi_awvalid && m_->s_axi_awready;
            const bool take_w = m_->s_axi_wvalid && m_->s_axi_wready;
            cycle();
            if (take_aw) { aw = true; m_->s_axi_awvalid = 0; }
            if (take_w) { w = true; m_->s_axi_wvalid = 0; }
        }
        check(!m_->s_axi_bvalid, "write response before the overlapping read");
        m_->s_axi_araddr = read_address;
        m_->s_axi_arvalid = 1;
        m_->s_axi_bready = 1;
        m_->s_axi_rready = 1;
        m_->eval();
        bool ar = false, r = false, b = false;
        uint32_t data = 0;
        while (!r || !b) {
            const bool take_ar = m_->s_axi_arvalid && m_->s_axi_arready;
            const bool take_r = m_->s_axi_rvalid && m_->s_axi_rready;
            const bool take_b = m_->s_axi_bvalid && m_->s_axi_bready;
            if (take_r) data = m_->s_axi_rdata;
            if (take_b) check(m_->s_axi_bresp == OKAY, "overlapping pop refused");
            cycle();
            if (take_ar) { ar = true; m_->s_axi_arvalid = 0; }
            if (take_r) { r = true; m_->s_axi_rready = 0; }
            if (take_b) { b = true; m_->s_axi_bready = 0; }
            m_->eval();
        }
        check(ar, "overlapping read not accepted");
        return data;
    }

    std::vector<Record> drain_timestamps(bool rx) {
        std::vector<Record> out;
        const uint32_t base = rx ? 0x100 : 0x140;
        while (read(0x020) & (rx ? 1U : 2U)) {
            uint32_t words[12];
            for (int i = 0; i < 12; ++i) words[i] = read(base + 4U * static_cast<uint32_t>(i));
            out.push_back(decode(words));
            write(base + 0x30, 1);
        }
        return out;
    }

    void check_counters(const std::string& where) {
        const std::pair<uint32_t, uint32_t> table[] = {
            {0x040, expect.rx_good}, {0x044, expect.rx_fcs}, {0x048, expect.rx_phy},
            {0x04c, expect.rx_runt}, {0x050, expect.rx_oversize}, {0x054, expect.rx_preamble},
            {0x058, expect.rx_overflow}, {0x05c, expect.rx_media}, {0x060, expect.rx_ps},
            {0x064, expect.rx_ps_drop}, {0x068, expect.rx_events}, {0x080, expect.tx_frames},
            {0x084, expect.tx_media}, {0x088, expect.tx_ps}, {0x08c, expect.tx_abort},
            {0x090, expect.tx_ps_drop}, {0x094, expect.tx_events}};
        for (const auto& [address, value] : table) {
            const uint32_t actual = read(address);
            if (actual != value) {
                char out[160];
                std::snprintf(out, sizeof out, "counter mismatch at %s: 0x%03x expected %u actual %u",
                              where.c_str(), address, value, actual);
                fail(out);
            }
        }
        ++counter_checks;
    }
    uint64_t counter_checks = 0;

    // ---- RX PHY model ----
    // Returns the tag. The tag marks byte 0 after the SFD.
    int inject(const Bytes& wire, int idle = 12, int preamble = 7, int error_at = -1, bool counts_frame = true) {
        const int tag = next_tag_++;
        for (int i = 0; i < preamble; ++i) rx_queue.push_back({0x55, true, false, -1});
        rx_queue.push_back({0xd5, true, false, -1});
        for (size_t i = 0; i < wire.size(); ++i) {
            rx_queue.push_back({wire[i], true, static_cast<int>(i) == error_at, i == 0 ? tag : -1});
        }
        for (int i = 0; i < idle; ++i) rx_queue.push_back({});
        rx_info[tag].latency_ns = rx_latency_ns;
        if (counts_frame && !wire.empty()) frame_ids_[tag] = frame_number_++;
        return tag;
    }
    void inject_symbols(const std::vector<Symbol>& symbols, int idle = 12) {
        rx_queue.insert(rx_queue.end(), symbols.begin(), symbols.end());
        for (int i = 0; i < idle; ++i) rx_queue.push_back({});
    }
    uint32_t frame_id(int tag) const { return frame_ids_.at(tag); }
    int rx_latency_ns = 0, tx_latency_ns = 0;

    // Expected RX capture: byte 0 is written into the crossing FIFO on the
    // third RXC edge after t_pin. The first system edge strictly later than
    // that write samples the Gray pointer; two edges later the FIFO registers
    // the entry, and the receive MAC captures the time one edge after that.
    u128 expected_rx(int tag, int64_t* ideal_error = nullptr) const {
        const RxInfo& info = rx_info.at(tag);
        check(info.t_pin >= 0, "frame was not transmitted by the PHY model");
        const int64_t write = info.t_pin + 3 * info.rx_period;
        const int64_t first = (write - SYS_PHASE) / SYS_PERIOD + 1;
        u128 value = timeline.at_edge(first + 3) - static_cast<u128>(RX_PIPELINE_NS + info.latency_ns) * Q32;
        if (mutation_ == "rx-timestamp") value += Q32;
        if (ideal_error) {
            const u128 ideal = timeline.at_time(info.t_pin) - static_cast<u128>(info.latency_ns) * Q32;
            *ideal_error = error_fs(value, ideal);
        }
        return value;
    }
    u128 expected_tx(int64_t t_ref, int latency_ns, int64_t* ideal_error = nullptr) const {
        const int64_t launch = t_ref - TX_PIPELINE_NS * FS_PER_NS - SYS_PHASE;
        check(launch % SYS_PERIOD == 0, "TX reference edge is not TX_PIPELINE_NS after a system edge");
        u128 value = timeline.at_edge(launch / SYS_PERIOD) + static_cast<u128>(TX_PIPELINE_NS + latency_ns) * Q32;
        if (mutation_ == "tx-timestamp") value += Q32;
        if (ideal_error) {
            const u128 ideal = timeline.at_time(t_ref) + static_cast<u128>(latency_ns) * Q32;
            *ideal_error = error_fs(value, ideal);
        }
        return value;
    }

private:
    int64_t now_ = 0;
    int64_t t_sys_rise_ = SYS_PHASE, t_sys_fall_ = SYS_PHASE + SYS_PERIOD / 2;
    int64_t t_txc_rise_ = SYS_PHASE + TXC_SHIFT, t_txc_fall_ = SYS_PHASE + TXC_SHIFT + SYS_PERIOD / 2;
    int64_t t_rx_rise_ = 5 * FS_PER_NS + 1234567, t_rx_fall_ = NEVER;
    int64_t t_rx_data_rise_ = 5 * FS_PER_NS + 1234567 - RX_DATA_LEAD, t_rx_data_fall_ = NEVER;
    Symbol current_;
    int next_tag_ = 0;
    uint32_t frame_number_ = 0;
    std::map<int, uint32_t> frame_ids_;
    bool payload_active_ = false;
    // TX PHY.
    uint8_t rise_nibble_ = 0;
    bool rise_ctl_ = false;
    int64_t rise_time_ = 0;
    bool tx_active_ = false;
    TxFrame tx_current_;
    std::vector<int64_t> tx_times_;
    Bytes tx_raw_;
    int64_t tx_idle_ = 0;
    uint64_t stall_counter_ = 0;

    void drive_time(int64_t edge) {
        const u128 value = timeline.at_edge(edge);
        const Stamp s = split(value);
        m_->ptp_seconds = s.seconds;
        m_->ptp_nanoseconds = s.nanoseconds;
        m_->ptp_fraction = s.fraction;
        const u128 ns = value >> 32;
        m_->ptp_now_ns[0] = static_cast<uint32_t>(ns);
        m_->ptp_now_ns[1] = static_cast<uint32_t>(ns >> 32);
        m_->ptp_now_ns[2] = static_cast<uint32_t>(ns >> 64);
    }

    void before_edge() {
        if (m_->m_axis_rx_tvalid && m_->m_axis_rx_tready) {
            ps_partial.push_back(m_->m_axis_rx_tdata);
            if (m_->m_axis_rx_tlast) {
                ps_frames.push_back(ps_partial);
                ps_partial.clear();
            }
        }
        if (m_->s_axis_tx_tvalid && m_->s_axis_tx_tready) {
            if (++ps_tx_offset == ps_tx_queue.front().size()) {
                ps_tx_queue.pop_front();
                ps_tx_offset = 0;
            }
        }
        if (m_->payload_valid && m_->payload_ready) {
            if (!payload_active_) {
                Payload p{};
                p.id = m_->payload_packet_id;
                p.arrival_low = static_cast<uint64_t>(m_->payload_arrival_ns[0]) |
                                (static_cast<uint64_t>(m_->payload_arrival_ns[1]) << 32);
                p.arrival_high = m_->payload_arrival_ns[2];
                payloads.push_back(p);
            }
            payload_active_ = !m_->payload_last;
        }
        if (m_->net_rx_reject_valid) net_rx_rejects.push_back(m_->net_rx_reject_reason);
        ++checked_cycles;
    }

    void after_edge() {
        ++sys_edge;
        drive_time(sys_edge);
        m_->ptp_flush = flush_request;
        flush_request = false;
        m_->tx_clock_step = step_request;
        step_request = false;
        if (!ps_tx_queue.empty()) {
            const Bytes& frame = ps_tx_queue.front();
            m_->s_axis_tx_tvalid = 1;
            m_->s_axis_tx_tdata = frame[ps_tx_offset];
            m_->s_axis_tx_tlast = ps_tx_offset + 1 == frame.size();
        } else {
            m_->s_axis_tx_tvalid = 0;
            m_->s_axis_tx_tlast = 0;
        }
        ++stall_counter_;
        m_->m_axis_rx_tready = rx_ready_mode == 1 || (rx_ready_mode == 2 && stall_counter_ % 7 < 4);
        m_->eval();
    }

    void txc_edge(bool rise) {
        if (rise) {
            rise_nibble_ = m_->rgmii_txd & 0x0f;
            rise_ctl_ = m_->rgmii_tx_ctl;
            rise_time_ = now_;
            return;
        }
        const uint8_t byte = static_cast<uint8_t>(rise_nibble_ | ((m_->rgmii_txd & 0x0f) << 4));
        const bool enable = rise_ctl_;
        const bool error = rise_ctl_ != static_cast<bool>(m_->rgmii_tx_ctl);
        if (enable) {
            if (!tx_active_) {
                tx_active_ = true;
                tx_current_ = TxFrame{};
                tx_current_.gap_before = tx_idle_;
                tx_raw_.clear();
                tx_times_.clear();
            }
            tx_raw_.push_back(byte);
            tx_times_.push_back(rise_time_);
            tx_current_.error = tx_current_.error || error;
            tx_idle_ = 0;
        } else {
            check(!error, "TX_ER outside a frame");
            if (tx_active_) finish_tx();
            ++tx_idle_;
        }
    }

    void finish_tx() {
        tx_active_ = false;
        TxFrame& f = tx_current_;
        f.preamble_ok = tx_raw_.size() > 8 && tx_raw_[7] == 0xd5 &&
                        std::all_of(tx_raw_.begin(), tx_raw_.begin() + 7, [](uint8_t b) { return b == 0x55; });
        if (tx_raw_.size() > 8) f.t_ref = tx_times_[8];
        if (f.preamble_ok && tx_raw_.size() >= 8 + 4) {
            Bytes body(tx_raw_.begin() + 8, tx_raw_.end());
            f.fcs_ok = crc32(body) == 0x2144df1cU;  // ~0xdebb20e3: residue after the FCS
            f.data.assign(body.begin(), body.end() - 4);
        }
        if (f.gap_before > 0) min_tx_gap = std::min(min_tx_gap, f.gap_before);
        tx_frames.push_back(f);
    }
};

// ---- Scenario helpers ----
constexpr uint64_t LOCAL_MAC = 0x020000000010ULL, PEER_MAC = 0x020000000020ULL;
constexpr uint64_t OTHER_MAC = 0x02000000aa01ULL, MASTER_MAC = 0x020000000001ULL;
constexpr uint32_t LOCAL_IP = 0xc0a8010aU, PEER_IP = 0xc0a80114U, MASTER_IP = 0xc0a80101U;

Udp media_udp(uint16_t id) {
    Udp u;
    u.dst_mac = LOCAL_MAC; u.src_mac = PEER_MAC; u.src_ip = PEER_IP; u.dst_ip = LOCAL_IP;
    u.src_port = MEDIA_PORT; u.dst_port = MEDIA_PORT; u.id = id; u.dscp = 34;
    return u;
}
Bytes payload_bytes(size_t length, uint8_t seed) {
    Bytes p(length);
    for (size_t i = 0; i < length; ++i) p[i] = static_cast<uint8_t>(seed * 31 + i * 13 + (i >> 8));
    return p;
}
// Expected tunnel_net_tx output for a looped payload (fpga/net_tx/README.md).
Bytes looped_frame(const Bytes& payload, uint32_t packet_id) {
    Udp u;
    u.dst_mac = PEER_MAC; u.src_mac = LOCAL_MAC; u.src_ip = LOCAL_IP; u.dst_ip = PEER_IP;
    u.src_port = MEDIA_PORT; u.dst_port = MEDIA_PORT; u.dscp = 34; u.ttl = 64;
    u.id = static_cast<uint16_t>(packet_id);
    return udp_frame(u, payload);
}
Bytes ptp_frame(const Ptp& p, uint16_t port, int vlan = -1, uint32_t dst_ip = 0xe0000181U) {
    Udp u;
    u.dst_mac = dst_ip == 0xe0000181U ? 0x01005e000181ULL : LOCAL_MAC;
    u.src_mac = MASTER_MAC; u.src_ip = MASTER_IP; u.dst_ip = dst_ip;
    u.src_port = port; u.dst_port = port; u.dscp = 46; u.ttl = 1; u.vlan = vlan;
    u.id = p.sequence;
    return udp_frame(u, ptp_message(p));
}

struct Tally {
    uint64_t scenarios = 0, rx_frames = 0, ps_frames = 0, ps_bytes = 0, tx_frames = 0, tx_bytes = 0;
    uint64_t rx_timestamps = 0, tx_timestamps = 0, media_payloads = 0, ts_drops = 0;
    uint64_t rx_second_borrows = 0, tx_second_carries = 0;
    int64_t rx_error_min = NEVER, rx_error_max = -NEVER, tx_error_min = NEVER, tx_error_max = -NEVER;
};

// PS stream frame indexes since reset: RX counts verified deliveries, TX
// counts frames accepted from the PS stream.
uint32_t ps_rx_index = 0, ps_tx_index = 0;

void expect_ps_frames(Bench& b, const std::vector<Bytes>& expected, Tally& tally, const std::string& where) {
    if (b.ps_frames.size() != expected.size()) {
        std::string sizes = " expected sizes:";
        for (const Bytes& f : expected) sizes += " " + std::to_string(f.size());
        sizes += "; actual sizes:";
        for (const Bytes& f : b.ps_frames) sizes += " " + std::to_string(f.size());
        std::printf("%s%s\n", where.c_str(), sizes.c_str());
        for (uint32_t a = 0x040; a <= 0x068; a += 4) std::printf("  rx[0x%03x]=%u\n", a, b.read(a));
    }
    check(b.ps_frames.size() == expected.size(),
          where + ": PS frame count expected " + std::to_string(expected.size()) + " actual " +
              std::to_string(b.ps_frames.size()));
    for (size_t i = 0; i < expected.size(); ++i) {
        if (b.ps_frames[i] != expected[i])
            fail(where + ": PS frame " + std::to_string(i) + " mismatch expected " + hex(expected[i]) +
                 " actual " + hex(b.ps_frames[i]));
        tally.ps_bytes += expected[i].size();
    }
    tally.ps_frames += expected.size();
    ps_rx_index += static_cast<uint32_t>(expected.size());
    b.ps_frames.clear();
    check(b.ps_partial.empty(), where + ": partial PS frame");
}

void expect_tx(Bench& b, const std::vector<Bytes>& expected, Tally& tally, const std::string& where,
               std::vector<int64_t>* refs = nullptr) {
    if (b.tx_frames.size() != expected.size()) {
        std::string sizes = " expected sizes:";
        for (const Bytes& f : expected) sizes += " " + std::to_string(f.size());
        sizes += "; actual sizes:";
        for (const TxFrame& f : b.tx_frames) sizes += " " + std::to_string(f.data.size()) + (f.error ? "E" : "");
        std::printf("%s%s\n", where.c_str(), sizes.c_str());
        for (uint32_t a = 0x080; a <= 0x094; a += 4) std::printf("  tx[0x%03x]=%u\n", a, b.read(a));
    }
    check(b.tx_frames.size() == expected.size(),
          where + ": TX frame count expected " + std::to_string(expected.size()) + " actual " +
              std::to_string(b.tx_frames.size()));
    for (size_t i = 0; i < expected.size(); ++i) {
        const TxFrame& f = b.tx_frames[i];
        check(!f.error && f.preamble_ok, where + ": TX framing error on frame " + std::to_string(i));
        Bytes want = expected[i];
        if (b.mutation_ == "frame-byte" && i == 0) want[want.size() - 1] ^= 1;
        check(f.fcs_ok, where + ": TX FCS invalid on frame " + std::to_string(i));
        if (f.data != want)
            fail(where + ": TX frame " + std::to_string(i) + " mismatch expected " + hex(want, 64) + " actual " +
                 hex(f.data, 64));
        if (refs) refs->push_back(f.t_ref);
        tally.tx_bytes += f.data.size();
    }
    tally.tx_frames += expected.size();
    b.tx_frames.clear();
}

void expect_record(Bench& b, const Record& r, u128 expected, const Ptp& p, uint64_t cookie, bool rx,
                   int64_t ideal_error, Tally& tally, const std::string& where) {
    const Stamp want = split(expected);
    if (!(r.stamp == want))
        fail(where + ": " + (rx ? "RX" : "TX") + " timestamp expected " + text(want) + " actual " + text(r.stamp));
    check(r.valid, where + ": timestamp not valid");
    check(r.cookie == cookie, where + ": cookie expected " + std::to_string(cookie) + " actual " +
                                  std::to_string(r.cookie));
    check(r.sequence == p.sequence && r.type == p.type && r.identity_clock == p.clock &&
              r.identity_port == p.port && !r.path && r.epoch == EPOCH && r.timeline == TIMELINE,
          where + ": timestamp identity mismatch");
    // Count compensations that cross a second boundary (seconds field changes).
    const u128 pipeline = static_cast<u128>(rx ? RX_PIPELINE_NS + b.rx_latency_ns : TX_PIPELINE_NS + b.tx_latency_ns) * Q32;
    if (split(rx ? expected + pipeline : expected - pipeline).seconds != want.seconds)
        ++(rx ? tally.rx_second_borrows : tally.tx_second_carries);
    // Documented bounds: RX within (-4, +4] ns plus increment error; TX exact.
    const int64_t slack = 50000;  // 50 ps: compensation in nominal ns vs a +200 ppm timeline
    if (rx) {
        check(ideal_error > -4 * FS_PER_NS - slack && ideal_error <= 4 * FS_PER_NS + slack,
              where + ": RX error vs pin time out of bounds: " + std::to_string(ideal_error) + " fs");
        tally.rx_error_min = std::min(tally.rx_error_min, ideal_error);
        tally.rx_error_max = std::max(tally.rx_error_max, ideal_error);
        ++tally.rx_timestamps;
    } else {
        check(ideal_error > -slack && ideal_error < slack,
              where + ": TX error vs TXC edge out of bounds: " + std::to_string(ideal_error) + " fs");
        tally.tx_error_min = std::min(tally.tx_error_min, ideal_error);
        tally.tx_error_max = std::max(tally.tx_error_max, ideal_error);
        ++tally.tx_timestamps;
    }
}

// ---- Scenarios ----
void configure(Bench& b) {
    b.write(0x014, MEDIA_PORT);
    b.write(0x010, 0x5f);  // rx, tx, media, rx ts, tx ts, irq; path A
    check(b.read(0x000) == 0x544d4143U && b.read(0x004) == 0x00010000U, "identity registers");
    check(b.read(0x008) == RX_PIPELINE_NS && b.read(0x00c) == TX_PIPELINE_NS, "pipeline constants");
    check(b.read(0x03c) == ((TS_DEPTH << 24) | (12U << 16) | (12U << 8)), "parameter register");
    Vtunnel_mac_test* m = b.m_;
    m->rxcfg_local_mac = LOCAL_MAC;
    m->rxcfg_local_ip = LOCAL_IP;
    m->rxcfg_media_port = MEDIA_PORT;
    m->rxcfg_valid = 1;
    m->txcfg_src_mac = LOCAL_MAC; m->txcfg_dst_mac = PEER_MAC;
    m->txcfg_src_ip = LOCAL_IP; m->txcfg_dst_ip = PEER_IP;
    m->txcfg_src_port = MEDIA_PORT; m->txcfg_dst_port = MEDIA_PORT;
    m->txcfg_valid = 1;
    m->eval();
    for (bool rx = false, tx = false; !rx || !tx;) {
        const bool take_rx = m->rxcfg_valid && m->rxcfg_ready, take_tx = m->txcfg_valid && m->txcfg_ready;
        b.cycle();
        if (take_rx) { rx = true; m->rxcfg_valid = 0; }
        if (take_tx) { tx = true; m->txcfg_valid = 0; }
        m->eval();
    }
    b.cycle();
    check(!m->rxcfg_error && !m->txcfg_error, "adapter configuration rejected");
}

void axi_contract(Bench& b, Tally& t) {
    b.read(0x0f0, SLVERR);
    b.read(0x102, SLVERR);
    b.write(0x000, 1, SLVERR);
    b.write(0x014, 319, SLVERR);
    b.write(0x014, 320, SLVERR);
    b.write(0x014, 0, SLVERR);
    b.write(0x014, 6000, SLVERR, 0x3);
    b.write(0x010, 0x80, SLVERR);
    b.write(0x130, 1, SLVERR);  // empty RX timestamp queue
    b.write(0x170, 1, SLVERR);
    check(b.read(0x014) == MEDIA_PORT && b.read(0x010) == 0x5f, "rejected writes changed configuration");
    check(b.read(0x024) == 0 && b.read(0x028) == 0 && !b.m_->irq, "idle timestamp queues");
    ++t.scenarios;
}

// Good non-media frames of many lengths reach the PS unchanged, back to back.
void ps_lengths(Bench& b, Tally& t) {
    std::vector<Bytes> expected;
    const size_t lengths[] = {60, 61, 64, 100, 127, 128, 255, 512, 1000, 1499, 1514, 1518};
    uint8_t seed = 1;
    for (size_t length : lengths) {
        Bytes f = raw_frame(LOCAL_MAC, OTHER_MAC, 0x88b5, length, seed++);
        b.inject(with_fcs(f));
        expected.push_back(f);
        Bytes arp = raw_frame(0xffffffffffffULL, OTHER_MAC, 0x0806, 60, seed++);
        b.inject(with_fcs(arp));
        expected.push_back(arp);
    }
    // IPv4 UDP to a non-media port, IPv4 with options, an IPv4 fragment and
    // TCP to the media port number: all are PS traffic.
    Udp control = media_udp(9);
    control.dst_port = 5141;
    expected.push_back(udp_frame(control, payload_bytes(200, 3)));
    Udp options = media_udp(10);
    options.ihl = 6;
    expected.push_back(udp_frame(options, payload_bytes(64, 4)));
    Udp fragment = media_udp(11);
    fragment.flags = 0x2000;
    expected.push_back(udp_frame(fragment, payload_bytes(100, 5)));
    Udp tcp = media_udp(12);
    tcp.protocol = 6;
    expected.push_back(udp_frame(tcp, payload_bytes(80, 6)));
    for (size_t i = expected.size() - 4; i < expected.size(); ++i) b.inject(with_fcs(expected[i]));
    b.settle();
    expect_ps_frames(b, expected, t, "ps-lengths");
    b.expect.rx_good += static_cast<uint32_t>(expected.size());
    b.expect.rx_ps += static_cast<uint32_t>(expected.size());
    t.rx_frames += expected.size();
    b.check_counters("ps-lengths");
    check(b.net_rx_rejects.empty() && b.payloads.empty(), "ps-lengths reached tunnel_net_rx");
    ++t.scenarios;
}

// Bad FCS, runts, oversize, RX_ER and preamble errors never reach the PS; a
// media-class bad frame reaches tunnel_net_rx flagged and is rejected there.
void bad_frames(Bench& b, Tally& t) {
    const Bytes good = raw_frame(LOCAL_MAC, OTHER_MAC, 0x88b5, 100, 9);
    Bytes bad_fcs = with_fcs(good);
    bad_fcs[50] ^= 0x01;
    b.inject(bad_fcs);
    Bytes bad_fcs_tail = with_fcs(good);
    bad_fcs_tail.back() ^= 0x80;
    b.inject(bad_fcs_tail);
    Bytes media_bad = with_fcs(udp_frame(media_udp(1), payload_bytes(64, 7)));
    media_bad[60] ^= 0xff;
    b.inject(media_bad);
    b.inject(with_fcs(raw_frame(LOCAL_MAC, OTHER_MAC, 0x88b5, 59, 1)));  // 63 bytes with FCS
    b.inject(with_fcs(raw_frame(LOCAL_MAC, OTHER_MAC, 0x88b5, 20, 2)));
    b.inject(Bytes{0x01, 0x02, 0x03});
    b.inject(Bytes{0x01, 0x02, 0x03, 0x04, 0x05});
    b.inject(with_fcs(raw_frame(LOCAL_MAC, OTHER_MAC, 0x88b5, 1519, 3)));  // 1523 with FCS
    b.inject(with_fcs(raw_frame(LOCAL_MAC, OTHER_MAC, 0x88b5, 3000, 4)));  // jabber
    b.inject(with_fcs(good), 12, 7, 40);                                   // RX_ER in byte 40
    Bytes media_good = with_fcs(udp_frame(media_udp(2), payload_bytes(64, 8)));
    b.inject(media_good, 12, 7, 70);                                       // media-class RX_ER
    // Preamble errors: data instead of 0xd5, and RX_DV with preamble only.
    std::vector<Symbol> broken;
    for (int i = 0; i < 4; ++i) broken.push_back({0x55, true, false, -1});
    broken.push_back({0x5d, true, false, -1});
    for (int i = 0; i < 30; ++i) broken.push_back({static_cast<uint8_t>(i), true, false, -1});
    b.inject_symbols(broken);
    std::vector<Symbol> preamble_only(7, Symbol{0x55, true, false, -1});
    b.inject_symbols(preamble_only);
    std::vector<Symbol> error_in_preamble{{0x55, true, false, -1}, {0x55, true, true, -1}, {0xd5, true, false, -1},
                                          {0x11, true, false, -1}};
    b.inject_symbols(error_in_preamble);
    // A good frame afterwards proves recovery; no FCS error leaks to the PS.
    b.inject(with_fcs(good));
    b.settle();
    expect_ps_frames(b, {good}, t, "bad-frames");
    b.expect.rx_fcs += 3;
    b.expect.rx_runt += 4;
    b.expect.rx_oversize += 2;
    b.expect.rx_phy += 2;
    b.expect.rx_preamble += 3;
    b.expect.rx_good += 1;
    b.expect.rx_ps += 1;
    b.expect.rx_media += 2;  // the two media-class bad frames are flagged to tunnel_net_rx
    b.check_counters("bad-frames");
    check(b.net_rx_rejects == std::vector<int>({1, 1}), "tunnel_net_rx did not reject flagged media frames by FCS");
    check(b.payloads.empty(), "bad media frame published");
    b.net_rx_rejects.clear();
    t.rx_frames += 15;
    ++t.scenarios;
}

// Media frames go through tunnel_net_rx -> tunnel_net_tx and out of the MAC.
// The payload arrival equals the exact RX timestamp in integer nanoseconds.
void media_loop(Bench& b, Tally& t) {
    const size_t lengths[] = {0, 1, 2, 100, 333, 1200, 1472, 17};
    std::vector<int> tags;
    std::vector<Bytes> payloads, expected;
    for (size_t i = 0; i < std::size(lengths); ++i) {
        payloads.push_back(payload_bytes(lengths[i], static_cast<uint8_t>(40 + i)));
        tags.push_back(b.inject(with_fcs(udp_frame(media_udp(static_cast<uint16_t>(i)), payloads.back()))));
    }
    b.settle(3000);
    check(b.payloads.size() == tags.size(), "media payload count");
    for (size_t i = 0; i < tags.size(); ++i) {
        const auto& p = b.payloads[i];
        check(p.id == b.frame_id(tags[i]), "media packet id");
        const u128 stamp = b.expected_rx(tags[i]);
        const u128 ns = stamp >> 32;
        if (p.arrival_low != static_cast<uint64_t>(ns) || p.arrival_high != static_cast<uint32_t>(ns >> 64))
            fail("media arrival_ns mismatch for payload " + std::to_string(i));
        expected.push_back(looped_frame(payloads[i], p.id));
    }
    expect_tx(b, expected, t, "media-loop");
    b.payloads.clear();
    b.expect.rx_good += static_cast<uint32_t>(tags.size());
    b.expect.rx_media += static_cast<uint32_t>(tags.size());
    b.expect.tx_frames += static_cast<uint32_t>(tags.size());
    b.expect.tx_media += static_cast<uint32_t>(tags.size());
    b.check_counters("media-loop");
    check(b.read(0x024) == 0, "media frames produced timestamps");
    t.media_payloads += tags.size();
    t.rx_frames += tags.size();
    ++t.scenarios;
}

struct SentPtp { int tag; Ptp ptp; uint32_t cookie; };

// PTP event messages on UDP 319 are timestamped; general messages, wrong
// versions and non-event types are delivered without a timestamp.
// Cookies are PS stream indexes: ps_rx_index plus the position in expected_ps.
std::vector<SentPtp> inject_ptp_mix(Bench& b, std::vector<Bytes>& expected_ps, uint16_t first_sequence,
                                    int count, int idle) {
    const uint32_t base = ps_rx_index;
    std::vector<SentPtp> sent;
    for (int i = 0; i < count; ++i) {
        Ptp p;
        p.type = static_cast<uint8_t>(i % 2);  // Sync, Delay_Req
        p.sequence = static_cast<uint16_t>(first_sequence + i);
        p.clock = 0x020000fffe000001ULL + static_cast<uint64_t>(i) * 0x0101;
        p.port = static_cast<uint16_t>(1 + i % 3);
        const int vlan = i % 4 == 3 ? 0x0123 : -1;
        const Bytes frame = ptp_frame(p, 319, vlan, p.type == 1 ? LOCAL_IP : 0xe0000181U);
        sent.push_back({b.inject(with_fcs(frame), idle), p, base + static_cast<uint32_t>(expected_ps.size())});
        expected_ps.push_back(frame);
        if (i % 3 == 0) {
            Ptp general = p;
            general.type = static_cast<uint8_t>(8 + i % 2);  // Follow_Up, Delay_Resp on 320
            const Bytes g = ptp_frame(general, 320);
            b.inject(with_fcs(g), idle);
            expected_ps.push_back(g);
        }
        if (i % 5 == 0) {
            Ptp odd = p;
            odd.type = 0xb;  // Announce on the event port: not an event message
            Bytes g = ptp_frame(odd, 319);
            b.inject(with_fcs(g), idle);
            expected_ps.push_back(g);
            Ptp old = p;
            old.version = 1;
            g = ptp_frame(old, 319);
            b.inject(with_fcs(g), idle);
            expected_ps.push_back(g);
        }
    }
    return sent;
}

void check_rx_records(Bench& b, const std::vector<SentPtp>& sent, Tally& t, const std::string& where) {
    const std::vector<Record> records = b.drain_timestamps(true);
    check(records.size() == sent.size(), where + ": RX timestamp count expected " + std::to_string(sent.size()) +
                                             " actual " + std::to_string(records.size()));
    for (size_t i = 0; i < sent.size(); ++i) {
        int64_t error = 0;
        const u128 expected = b.expected_rx(sent[i].tag, &error);
        expect_record(b, records[i], expected, sent[i].ptp, sent[i].cookie, true, error, t,
                      where + " record " + std::to_string(i));
    }
}

void ptp_rx_batch(Bench& b, Tally& t, const std::string& where, int count, int idle) {
    std::vector<Bytes> expected;
    const auto sent = inject_ptp_mix(b, expected, static_cast<uint16_t>(0xfff0 + t.rx_timestamps), count, idle);
    b.settle();
    check(b.m_->irq, where + ": interrupt not raised");
    expect_ps_frames(b, expected, t, where);
    b.expect.rx_good += static_cast<uint32_t>(expected.size());
    b.expect.rx_ps += static_cast<uint32_t>(expected.size());
    b.expect.rx_events += static_cast<uint32_t>(sent.size());
    t.rx_frames += expected.size();
    check_rx_records(b, sent, t, where);
    check(!b.m_->irq, where + ": interrupt still raised");
    b.check_counters(where);
}
void ptp_rx(Bench& b, Tally& t, const std::string& where, int count, int idle) {
    for (int done = 0; done < count; done += TS_DEPTH) ptp_rx_batch(b, t, where, std::min(TS_DEPTH, count - done), idle);
    ++t.scenarios;
}

// PS frames, including PTP event messages, padding and dropped sizes.
struct SentTx { Ptp ptp; uint32_t cookie; size_t position; bool event; };
void ps_transmit_batch(Bench& b, Tally& t, const std::string& where, int count) {
    std::vector<Bytes> expected;
    std::vector<SentTx> events;
    for (int i = 0; i < count; ++i) {
        Ptp p;
        p.type = static_cast<uint8_t>(i % 2);
        p.sequence = static_cast<uint16_t>(0x100 + t.tx_timestamps + static_cast<uint64_t>(i));
        p.clock = 0x020000fffe000010ULL;
        p.port = 1;
        const Bytes frame = ptp_frame(p, 319, i % 3 == 2 ? 0x0042 : -1, p.type == 1 ? MASTER_IP : 0xe0000181U);
        b.ps_tx_queue.push_back(frame);
        events.push_back({p, ps_tx_index++, expected.size(), true});
        expected.push_back(frame);
        Ptp follow = p;
        follow.type = 8;
        const Bytes general = ptp_frame(follow, 320);
        b.ps_tx_queue.push_back(general);
        ++ps_tx_index;
        expected.push_back(general);
        const Bytes small = raw_frame(OTHER_MAC, LOCAL_MAC, 0x0806, 14 + static_cast<size_t>(i) * 5, 77);
        b.ps_tx_queue.push_back(small);
        ++ps_tx_index;
        Bytes padded = small;
        padded.resize(std::max<size_t>(60, small.size()), 0);
        expected.push_back(padded);
    }
    // Dropped at the PS input: 13 bytes (no Ethernet header) and 1519 bytes.
    b.ps_tx_queue.push_back(Bytes(13, 0xaa));
    b.ps_tx_queue.push_back(raw_frame(OTHER_MAC, LOCAL_MAC, 0x88b5, 1519, 5));
    b.expect.tx_ps_drop += 2;
    const Bytes last = raw_frame(OTHER_MAC, LOCAL_MAC, 0x88b5, 1518, 6);
    b.ps_tx_queue.push_back(last);
    ++ps_tx_index;
    expected.push_back(last);
    b.settle(2000);
    std::vector<int64_t> refs;
    expect_tx(b, expected, t, where, &refs);
    b.expect.tx_frames += static_cast<uint32_t>(expected.size());
    b.expect.tx_ps += static_cast<uint32_t>(expected.size());
    b.expect.tx_events += static_cast<uint32_t>(events.size());
    const std::vector<Record> records = b.drain_timestamps(false);
    check(records.size() == events.size(), where + ": TX timestamp count");
    for (size_t i = 0; i < events.size(); ++i) {
        int64_t error = 0;
        const u128 expected_stamp = b.expected_tx(refs[events[i].position], b.tx_latency_ns, &error);
        expect_record(b, records[i], expected_stamp, events[i].ptp, events[i].cookie, false, error, t,
                      where + " record " + std::to_string(i));
    }
    b.check_counters(where);
}
void ps_transmit(Bench& b, Tally& t, const std::string& where, int count) {
    for (int done = 0; done < count; done += TS_DEPTH)
        ps_transmit_batch(b, t, where, std::min(TS_DEPTH, count - done));
    ++t.scenarios;
}

// Line rate both ways: RX bursts with the minimum gap; TX keeps 12-byte gaps.
void line_rate(Bench& b, Tally& t) {
    std::vector<Bytes> expected_ps, expected_tx;
    std::vector<int> media_tags;
    std::vector<Bytes> media_payloads;
    for (int i = 0; i < 120; ++i) {
        if (i % 4 == 1) {
            media_payloads.push_back(payload_bytes(static_cast<size_t>(18 + (i * 37) % 1400), static_cast<uint8_t>(i)));
            media_tags.push_back(b.inject(with_fcs(udp_frame(media_udp(static_cast<uint16_t>(i)), media_payloads.back()))));
        } else {
            const Bytes f = raw_frame(LOCAL_MAC, OTHER_MAC, 0x88b5, static_cast<size_t>(60 + (i * 97) % 1459),
                                      static_cast<uint8_t>(i));
            b.inject(with_fcs(f));
            expected_ps.push_back(f);
        }
    }
    for (int i = 0; i < 12; ++i) {
        const Bytes f = raw_frame(OTHER_MAC, LOCAL_MAC, 0x88b5, static_cast<size_t>(60 + i * 111), static_cast<uint8_t>(i));
        b.ps_tx_queue.push_back(f);
        ++ps_tx_index;
    }
    b.min_tx_gap = NEVER;
    b.settle(4000);
    expect_ps_frames(b, expected_ps, t, "line-rate");
    // TX order mixes media (strict priority) and PS frames; check each source in order.
    std::vector<Bytes> media_seen, ps_seen;
    for (const TxFrame& f : b.tx_frames) {
        check(!f.error && f.fcs_ok && f.preamble_ok, "line-rate TX framing");
        (f.data.size() >= 14 && f.data[12] == 0x08 && f.data[13] == 0x00 ? media_seen : ps_seen).push_back(f.data);
        t.tx_bytes += f.data.size();
    }
    t.tx_frames += b.tx_frames.size();
    b.tx_frames.clear();
    check(b.payloads.size() == media_tags.size() && media_seen.size() == media_tags.size(), "line-rate media count");
    for (size_t i = 0; i < media_tags.size(); ++i) {
        check(b.payloads[i].id == b.frame_id(media_tags[i]), "line-rate media id");
        const u128 ns = b.expected_rx(media_tags[i]) >> 32;
        check(b.payloads[i].arrival_low == static_cast<uint64_t>(ns), "line-rate media arrival_ns");
        check(media_seen[i] == looped_frame(media_payloads[i], b.payloads[i].id), "line-rate media frame");
    }
    b.payloads.clear();
    check(ps_seen.size() == 12, "line-rate PS TX count");
    for (int i = 0; i < 12; ++i)
        check(ps_seen[static_cast<size_t>(i)] ==
                  raw_frame(OTHER_MAC, LOCAL_MAC, 0x88b5, static_cast<size_t>(60 + i * 111), static_cast<uint8_t>(i)),
              "line-rate PS TX frame");
    check(b.min_tx_gap == 12, "minimum TX inter-frame gap is " + std::to_string(b.min_tx_gap) + ", expected 12");
    const auto n = static_cast<uint32_t>(media_tags.size());
    b.expect.rx_good += 120;
    b.expect.rx_ps += 120 - n;
    b.expect.rx_media += n;
    b.expect.tx_frames += n + 12;
    b.expect.tx_media += n;
    b.expect.tx_ps += 12;
    b.check_counters("line-rate");
    t.rx_frames += 120;
    t.media_payloads += n;
    ++t.scenarios;
}

// A full queue keeps its oldest records and counts every lost event.
void timestamp_overflow(Bench& b, Tally& t) {
    std::vector<Bytes> expected;
    const auto sent = inject_ptp_mix(b, expected, 0x2000, TS_DEPTH + 3, 40);
    b.settle();
    expect_ps_frames(b, expected, t, "rx-overflow");
    check(b.read(0x024) == TS_DEPTH && b.read(0x02c) == 3 && (b.read(0x020) & 4U), "RX queue overflow state");
    // Read ordering: a read issued during the pop write sees the next head.
    std::vector<SentPtp> kept(sent.begin(), sent.begin() + TS_DEPTH);
    uint32_t words[12];
    for (int i = 0; i < 12; ++i) words[i] = b.read(0x100 + 4U * static_cast<uint32_t>(i));
    const Record first = decode(words);
    int64_t first_error = 0;
    expect_record(b, first, b.expected_rx(kept[0].tag, &first_error), kept[0].ptp, kept[0].cookie, true,
                  first_error, t, "rx-overflow record 0");
    const uint32_t overlapped = b.pop_then_read(0x130, 0x104);
    check(overlapped == b.read(0x104) && overlapped != words[1], "read during pop returned the old head");
    kept.erase(kept.begin());
    check_rx_records(b, kept, t, "rx-overflow");
    b.expect.rx_good += static_cast<uint32_t>(expected.size());
    b.expect.rx_ps += static_cast<uint32_t>(expected.size());
    b.expect.rx_events += static_cast<uint32_t>(sent.size());
    t.rx_frames += expected.size();
    t.ts_drops += 3;
    // TX: six event frames, no pops: four kept, two lost.
    std::vector<Bytes> tx_expected;
    std::vector<Ptp> tx_ptps;
    for (int i = 0; i < TS_DEPTH + 2; ++i) {
        Ptp p;
        p.sequence = static_cast<uint16_t>(0x3000 + i);
        p.clock = 0x0200aafffe000001ULL;
        const Bytes f = ptp_frame(p, 319);
        b.ps_tx_queue.push_back(f);
        tx_expected.push_back(f);
        tx_ptps.push_back(p);
    }
    b.settle(2000);
    std::vector<int64_t> refs;
    expect_tx(b, tx_expected, t, "tx-overflow", &refs);
    check(b.read(0x028) == TS_DEPTH && b.read(0x034) == 2 && (b.read(0x020) & 8U), "TX queue overflow state");
    const std::vector<Record> records = b.drain_timestamps(false);
    check(records.size() == TS_DEPTH, "TX overflow kept records");
    for (size_t i = 0; i < records.size(); ++i) {
        int64_t error = 0;
        expect_record(b, records[i], b.expected_tx(refs[i], b.tx_latency_ns, &error), tx_ptps[i], ps_tx_index + i,
                      false, error, t, "tx-overflow record " + std::to_string(i));
    }
    ps_tx_index += static_cast<uint32_t>(tx_expected.size());
    b.expect.tx_frames += static_cast<uint32_t>(tx_expected.size());
    b.expect.tx_ps += static_cast<uint32_t>(tx_expected.size());
    b.expect.tx_events += static_cast<uint32_t>(tx_expected.size());
    t.ts_drops += 2;
    b.check_counters("timestamp-overflow");
    ++t.scenarios;
}

// A timeline change flushes queued records and counts them.
void timestamp_flush(Bench& b, Tally& t) {
    std::vector<Bytes> expected;
    const auto sent = inject_ptp_mix(b, expected, 0x4000, 2, 40);
    b.settle();
    expect_ps_frames(b, expected, t, "flush");
    check(b.read(0x024) == 2, "records before flush");
    const uint32_t before = b.read(0x030);
    b.flush_request = true;
    b.cycles(2);
    check(b.read(0x024) == 0 && b.read(0x030) == before + 2, "flush did not discard and count");
    b.expect.rx_good += static_cast<uint32_t>(expected.size());
    b.expect.rx_ps += static_cast<uint32_t>(expected.size());
    b.expect.rx_events += static_cast<uint32_t>(sent.size());
    t.rx_frames += expected.size();
    b.check_counters("flush");
    ++t.scenarios;
}

// PS RX buffer full: whole frames are dropped and counted; queued frames stay intact.
void ps_overflow(Bench& b, Tally& t) {
    b.rx_ready_mode = 0;
    std::vector<Bytes> frames;
    for (int i = 0; i < 6; ++i) {
        frames.push_back(raw_frame(LOCAL_MAC, OTHER_MAC, 0x88b5, 1000, static_cast<uint8_t>(90 + i)));
        b.inject(with_fcs(frames.back()));
    }
    b.settle();
    b.rx_ready_mode = 2;
    b.cycles(20000);
    b.rx_ready_mode = 1;
    expect_ps_frames(b, {frames[0], frames[1], frames[2], frames[3]}, t, "ps-overflow");
    b.expect.rx_good += 6;
    b.expect.rx_ps += 4;
    b.expect.rx_ps_drop += 2;
    b.check_counters("ps-overflow");
    t.rx_frames += 6;
    ++t.scenarios;
}

// A media frame cancelled by tunnel_net_tx (clock step) ends with TX_ER.
void media_abort(Bench& b, Tally& t) {
    const Bytes payload = payload_bytes(1400, 3);
    const int tag = b.inject(with_fcs(udp_frame(media_udp(77), payload)));
    int guard = 0;
    while (!(b.m_->rgmii_tx_ctl && b.payloads.size() == 1)) {
        b.cycle();
        check(++guard < 100000, "media abort: frame never started");
    }
    b.cycles(200);
    b.step_request = true;
    b.settle(500);
    check(b.tx_frames.size() == 1 && b.tx_frames[0].error, "aborted media frame without TX_ER");
    check(b.payloads[0].id == b.frame_id(tag), "media abort id");
    b.tx_frames.clear();
    b.payloads.clear();
    b.expect.rx_good += 1;
    b.expect.rx_media += 1;
    b.expect.tx_abort += 1;
    b.check_counters("media-abort");
    t.rx_frames += 1;
    ++t.scenarios;
}

// RXC 2 % faster than the system clock overflows the crossing FIFO inside a
// long frame. The frame is counted and dropped; short frames still pass.
void crossing_overflow(Bench& b, Tally& t) {
    b.rx_period = SYS_PERIOD * 98 / 100;
    const Bytes long_frame = raw_frame(LOCAL_MAC, OTHER_MAC, 0x88b5, 1500, 1);
    const Bytes short_frame = raw_frame(LOCAL_MAC, OTHER_MAC, 0x88b5, 80, 2);
    b.inject(with_fcs(long_frame), 100);
    b.inject(with_fcs(short_frame), 100);
    b.settle();
    b.rx_period = SYS_PERIOD;
    expect_ps_frames(b, {short_frame}, t, "crossing-overflow");
    b.expect.rx_overflow += 1;
    b.expect.rx_good += 1;
    b.expect.rx_ps += 1;
    b.check_counters("crossing-overflow");
    t.rx_frames += 2;
    ++t.scenarios;
}

}  // namespace

int main(int argc, char** argv) {
    Verilated::commandArgs(argc, argv);
    const std::string mutation = argc > 1 ? argv[1] : "";
    Tally t;
    try {
        Bench b(mutation);
        // +200 ppm increment exercises the fraction; scenarios move the second boundary.
        b.timeline.base = ((static_cast<u128>(1790000000ULL) * NS_PER_SECOND + 999930000ULL) << 32) | 0x12345678U;
        b.timeline.increment = (static_cast<u128>(8) << 32) + 6871948U;
        b.reset();
        configure(b);
        axi_contract(b, t);
        ps_lengths(b, t);
        bad_frames(b, t);
        media_loop(b, t);
        ptp_rx(b, t, "ptp-rx", 12, 30);
        ps_transmit(b, t, "ptp-tx", 6);
        // Compensation registers, across the second boundary: RX subtracts and
        // TX adds a configured PHY latency; 60 us spans the boundary.
        b.write(0x018, 60000);
        b.write(0x01c, 60000);
        b.rx_latency_ns = 60000;
        b.tx_latency_ns = 60000;
        b.place_second_boundary(20000);
        ptp_rx(b, t, "ptp-rx-latency", 16, 300);
        b.place_second_boundary(30000);
        ps_transmit(b, t, "ptp-tx-latency", 8);
        check(t.rx_second_borrows > 0 && t.tx_second_carries > 0, "second boundary not exercised");
        b.write(0x018, 237);
        b.write(0x01c, 0);
        b.rx_latency_ns = 237;
        b.tx_latency_ns = 0;
        line_rate(b, t);
        // Independent RXC: +100 ppm and -100 ppm sweep the crossing phase.
        b.rx_period = SYS_PERIOD + 800;
        ptp_rx(b, t, "ptp-rx-plus100ppm", 40, 1000);
        b.rx_period = SYS_PERIOD - 800;
        ptp_rx(b, t, "ptp-rx-minus100ppm", 40, 1000);
        b.rx_period = SYS_PERIOD + 800;
        line_rate(b, t);
        b.rx_period = SYS_PERIOD;
        timestamp_overflow(b, t);
        timestamp_flush(b, t);
        ps_overflow(b, t);
        media_abort(b, t);
        crossing_overflow(b, t);
        check(b.rx_queue.empty() && b.ps_tx_queue.empty() && b.tx_frames.empty() && b.ps_frames.empty(),
              "unconsumed traffic at the end");
        std::printf(
            "PASS mac scenarios=%" PRIu64 " rx_frames=%" PRIu64 " ps_frames=%" PRIu64 " ps_bytes=%" PRIu64
            " tx_frames=%" PRIu64 " tx_bytes=%" PRIu64 " rx_timestamps=%" PRIu64 " tx_timestamps=%" PRIu64
            " media_payloads=%" PRIu64 " ts_drops=%" PRIu64 " counter_checks=%" PRIu64 " cycles=%" PRIu64
            " rx_symbols=%" PRIu64 "\n",
            t.scenarios, t.rx_frames, t.ps_frames, t.ps_bytes, t.tx_frames, t.tx_bytes, t.rx_timestamps,
            t.tx_timestamps, t.media_payloads, t.ts_drops, b.counter_checks, b.checked_cycles, b.rx_symbols);
        std::printf("timestamp error vs pin time: rx_min_fs=%" PRId64 " rx_max_fs=%" PRId64 " tx_min_fs=%" PRId64
                    " tx_max_fs=%" PRId64 " rx_second_borrows=%" PRIu64 " tx_second_carries=%" PRIu64 "\n",
                    t.rx_error_min, t.rx_error_max, t.tx_error_min, t.tx_error_max, t.rx_second_borrows,
                    t.tx_second_carries);
    } catch (const Fail& error) {
        std::printf("FAIL %s\n", error.what());
        return 1;
    }
    return 0;
}
