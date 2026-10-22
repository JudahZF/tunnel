// Co-simulation server: the Verilated PS-facing blocks of one Qubit 2 port
// (tunnel_mac_ps_test.sv) driven by the Rust drivers over stdin/stdout.
// Time is in femtoseconds. The system clock is 125 MHz; RXC is an
// independent clock (125 MHz − 100 ppm) with RXD/RX_CTL changing 2 ns before each edge;
// TXC is the system clock (TXC_SHIFT_NS=0, the DP83867 adds the TX delay).
// The injected PTP time is base + k * 8 ns before system edge k. Two
// DP83867 MDIO models (../../../mdio/tests/dp83867_model.h) sit on the MDIO
// bus at addresses 1 and 3, reset by phy_reset_n[0] and [1].
//
// One command per line; each reply is one line ("ERR ..." ends the run):
//   R <addr>              -> <data> <resp>        AXI read, address [13:12] selects
//   W <addr> <data>       -> <resp>               AXI write
//   RX <hex frame>        -> <tag>                queue a frame (adds preamble, SFD, FCS)
//   RUN <cycles>          -> ok
//   NOW                   -> <fs>
//   RXPIN <tag>           -> <q32> | none         PTP time at the frame's RXC pin edge
//   TX                    -> <hex> <q32> | none   next sent frame (no FCS), PTP time at its TXC pin edge
//   PHY <n> CABLE <up> <leader> <skew>  -> ok
//   PHY <n> BASIC <reg>   -> <value>              model register, no MDIO
//   PHY <n> EXT <reg>     -> <value>
//   PHY <n> SWRESET <0|1> -> ok                   IEEE (0) or global (1) reset by the PHY itself
//   PHY <n> STATS         -> <errors> <early frames> <unmodeled writes> <resets>
//   QUIT
// COSIM_MUTATION=rx-pin (+5 ns) or tx-pin (+1 ns) moves the reported pin time, so
// that the Rust checks must fail (runner self-check).
#include "Vtunnel_mac_ps_test.h"
#include "verilated.h"

#include "../../../mdio/tests/dp83867_model.h"

#include <array>
#include <cinttypes>
#include <cstdlib>
#include <cstdint>
#include <cstdio>
#include <deque>
#include <iostream>
#include <limits>
#include <map>
#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

namespace {

using u128 = unsigned __int128;
using Bytes = std::vector<uint8_t>;

constexpr int64_t FS_PER_NS = 1000000;
constexpr int64_t SYS_PERIOD = 8 * FS_PER_NS, SYS_PHASE = 3 * FS_PER_NS;
// RXC is 100 ppm slow, so its phase against the system clock moves
// between frames and the RX capture quantization varies.
constexpr int64_t RX_PERIOD = 8 * FS_PER_NS + 800;
constexpr int64_t RX_DATA_LEAD = 2 * FS_PER_NS;
constexpr int64_t PHY_DELAY = 10 * FS_PER_NS;
constexpr int64_t NEVER = std::numeric_limits<int64_t>::max();
constexpr uint64_t NS_PER_SECOND = 1000000000ULL;
constexpr u128 Q32 = static_cast<u128>(1) << 32;
constexpr uint64_t BASE_SECONDS = 1790000037ULL;
constexpr uint64_t TIMELINE = 1;

struct Fail : std::runtime_error {
    using std::runtime_error::runtime_error;
};
[[noreturn]] void fail(const std::string& message) { throw Fail(message); }

uint32_t crc32(const Bytes& bytes) {
    uint32_t crc = 0xffffffffU;
    for (uint8_t byte : bytes) {
        crc ^= byte;
        for (int bit = 0; bit < 8; ++bit) crc = (crc >> 1) ^ ((crc & 1U) ? 0xedb88320U : 0U);
    }
    return ~crc;
}

std::string hex(const Bytes& bytes) {
    std::string out;
    char text[4];
    for (uint8_t byte : bytes) {
        std::snprintf(text, sizeof text, "%02x", byte);
        out += text;
    }
    return out;
}
Bytes unhex(const std::string& text) {
    if (text.size() % 2) fail("odd hex length");
    Bytes out;
    for (size_t i = 0; i < text.size(); i += 2) out.push_back(static_cast<uint8_t>(std::stoul(text.substr(i, 2), nullptr, 16)));
    return out;
}
std::string q32(u128 value) {
    char text[48];
    std::snprintf(text, sizeof text, "%016" PRIx64 "%016" PRIx64, static_cast<uint64_t>(value >> 64),
                  static_cast<uint64_t>(value));
    return text;
}

struct Symbol {
    uint8_t data = 0;
    bool dv = false;
    int tag = -1;
};

struct Pending {
    int64_t at = NEVER;
    bool driving = false, value = true;
};

class Bench {
public:
    Bench() {
        m_ = new Vtunnel_mac_ps_test;
        m_->ptp_epoch = 1;
        m_->ptp_timeline = TIMELINE;
        m_->ptp_time_valid = 1;
        m_->phy_int_n = 3;
        m_->mdio_i = 1;
        drive_time(0);
        m_->rst = 1;
        for (int i = 0; i < 8; ++i) cycle();
        m_->rst = 0;
        cycle();
    }
    ~Bench() { delete m_; }
    Bench(const Bench&) = delete;
    Bench& operator=(const Bench&) = delete;

    std::array<dp83867::Model, 2> phys{dp83867::Model(1, 0x0035), dp83867::Model(3, 0x0077)};

    int64_t now() const { return now_; }

    void cycle() {
        const int64_t edge = sys_edge_;
        while (sys_edge_ == edge) step();
    }

    uint32_t read(uint32_t address, uint32_t* resp) {
        m_->s_axi_araddr = address;
        m_->s_axi_arvalid = 1;
        m_->eval();
        for (bool accepted = false; !accepted;) {
            accepted = m_->s_axi_arready;
            cycle();
        }
        m_->s_axi_arvalid = 0;
        m_->s_axi_rready = 1;
        m_->eval();
        uint32_t data = 0;
        for (bool done = false; !done;) {
            done = m_->s_axi_rvalid;
            data = m_->s_axi_rdata;
            *resp = m_->s_axi_rresp;
            cycle();
        }
        m_->s_axi_rready = 0;
        return data;
    }
    uint32_t write(uint32_t address, uint32_t data) {
        m_->s_axi_awaddr = address;
        m_->s_axi_awvalid = 1;
        m_->s_axi_wdata = data;
        m_->s_axi_wstrb = 0xf;
        m_->s_axi_wvalid = 1;
        m_->eval();
        for (bool aw = false, w = false; !aw || !w;) {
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
        return resp;
    }

    int inject(const Bytes& frame) {
        const int tag = next_tag_++;
        Bytes wire = frame;
        const uint32_t fcs = crc32(wire);
        for (int i = 0; i < 4; ++i) wire.push_back(static_cast<uint8_t>(fcs >> (8 * i)));
        for (int i = 0; i < 7; ++i) rx_queue_.push_back({0x55, true, -1});
        rx_queue_.push_back({0xd5, true, -1});
        for (size_t i = 0; i < wire.size(); ++i) rx_queue_.push_back({wire[i], true, i == 0 ? tag : -1});
        for (int i = 0; i < 12; ++i) rx_queue_.push_back({});
        return tag;
    }
    bool rx_pin(int tag, u128* value) const {
        const auto found = rx_pin_.find(tag);
        if (found == rx_pin_.end()) return false;
        *value = at_time(found->second) + (mutation("rx-pin") ? 5 * Q32 : 0);
        return true;
    }
    bool pop_tx(Bytes* frame, u128* value) {
        if (tx_frames_.empty()) return false;
        *frame = tx_frames_.front().first;
        *value = at_time(tx_frames_.front().second) + (mutation("tx-pin") ? Q32 : 0);
        tx_frames_.pop_front();
        return true;
    }
    uint64_t contentions = 0;

private:
    static bool mutation(const char* name) {
        const char* value = std::getenv("COSIM_MUTATION");
        return value != nullptr && std::string(value) == name;
    }
    static u128 at_edge(int64_t k) {
        return (static_cast<u128>(BASE_SECONDS) * NS_PER_SECOND << 32) + static_cast<u128>(k) * (8 * Q32);
    }
    // PTP time at a femtosecond instant: linear between system edges.
    static u128 at_time(int64_t fs) {
        const int64_t offset = fs - SYS_PHASE;
        return (static_cast<u128>(BASE_SECONDS) * NS_PER_SECOND << 32) +
               static_cast<u128>(offset) * (8 * Q32) / static_cast<u128>(SYS_PERIOD);
    }
    void drive_time(int64_t edge) {
        const u128 value = at_edge(edge);
        const u128 ns = value >> 32;
        m_->ptp_seconds = static_cast<uint64_t>(ns / NS_PER_SECOND);
        m_->ptp_nanoseconds = static_cast<uint32_t>(ns % NS_PER_SECOND);
        m_->ptp_fraction = static_cast<uint32_t>(value);
        m_->ptp_now_ns[0] = static_cast<uint32_t>(ns);
        m_->ptp_now_ns[1] = static_cast<uint32_t>(ns >> 32);
        m_->ptp_now_ns[2] = static_cast<uint32_t>(ns >> 64);
    }

    void step() {
        int64_t t = std::min({t_sys_rise_, t_sys_fall_, t_rx_rise_, t_rx_fall_, t_rx_data_rise_, t_rx_data_fall_});
        for (const Pending& p : pending_) t = std::min(t, p.at);
        now_ = t;
        for (size_t i = 0; i < phys.size(); ++i) {
            if (pending_[i].at == t) {
                phy_driving_[i] = pending_[i].driving;
                phy_value_[i] = pending_[i].value;
                pending_[i].at = NEVER;
            }
        }
        if (t_rx_data_rise_ == t) {
            current_ = Symbol{};
            if (!rx_queue_.empty()) {
                current_ = rx_queue_.front();
                rx_queue_.pop_front();
            }
            m_->rgmii_rxd = current_.data & 0x0f;
            m_->rgmii_rx_ctl = current_.dv;
            t_rx_data_rise_ = NEVER;
        }
        if (t_rx_data_fall_ == t) {
            m_->rgmii_rxd = current_.data >> 4;
            m_->rgmii_rx_ctl = current_.dv;
            t_rx_data_fall_ = NEVER;
        }
        const bool sys_rise = t_sys_rise_ == t, sys_fall = t_sys_fall_ == t;
        if (sys_rise) { m_->clk = 1; t_sys_rise_ += SYS_PERIOD; }
        if (sys_fall) { m_->clk = 0; t_sys_fall_ += SYS_PERIOD; }
        if (t_rx_rise_ == t) {
            m_->rgmii_rxc = 1;
            t_rx_fall_ = t + RX_PERIOD / 2;
            t_rx_rise_ = t + RX_PERIOD;
            t_rx_data_fall_ = t_rx_fall_ - RX_DATA_LEAD;
            t_rx_data_rise_ = t_rx_rise_ - RX_DATA_LEAD;
            if (current_.tag >= 0) rx_pin_[current_.tag] = t;
        }
        if (t_rx_fall_ == t) { m_->rgmii_rxc = 0; t_rx_fall_ = NEVER; }
        resolve();
        const bool mdc_before = m_->mdc;
        m_->eval();
        if (m_->mdc && !mdc_before) mdc_rise();
        resolve();
        m_->eval();
        if (sys_rise) {
            ++sys_edge_;
            drive_time(sys_edge_);
            sync_reset_pins();
            m_->eval();
            txc_edge(true);
        }
        if (sys_fall) txc_edge(false);
    }

    void resolve() {
        int drivers = 0;
        bool line = true;
        if (!m_->mdio_t) {
            ++drivers;
            line = m_->mdio_o;
        }
        for (size_t i = 0; i < phys.size(); ++i) {
            if (phy_driving_[i]) {
                ++drivers;
                line = phy_value_[i];
            }
        }
        if (drivers > 1) ++contentions;
        m_->mdio_i = line;
        line_ = line;
    }
    void mdc_rise() {
        for (size_t i = 0; i < phys.size(); ++i) {
            phys[i].mdc_rise(line_, now_);
            if (phys[i].driving() != phy_driving_[i] || phys[i].output() != phy_value_[i])
                pending_[i] = {now_ + PHY_DELAY, phys[i].driving(), phys[i].output()};
        }
    }
    void sync_reset_pins() {
        for (size_t i = 0; i < phys.size(); ++i) {
            const bool level = (m_->phy_reset_n >> i) & 1U;
            if (level != reset_level_[i]) {
                phys[i].set_reset_n(level, now_);
                reset_level_[i] = level;
                if (!level) {
                    phy_driving_[i] = false;
                    pending_[i].at = NEVER;
                }
            }
        }
    }

    void txc_edge(bool rise) {
        if (rise) {
            rise_nibble_ = m_->rgmii_txd & 0x0f;
            rise_ctl_ = m_->rgmii_tx_ctl;
            rise_time_ = now_;
            return;
        }
        const uint8_t byte = static_cast<uint8_t>(rise_nibble_ | ((m_->rgmii_txd & 0x0f) << 4));
        if (rise_ctl_ != static_cast<bool>(m_->rgmii_tx_ctl)) fail("TX_ER on the wire");
        if (rise_ctl_) {
            if (!tx_active_) {
                tx_active_ = true;
                tx_raw_.clear();
                tx_times_.clear();
            }
            tx_raw_.push_back(byte);
            tx_times_.push_back(rise_time_);
        } else if (tx_active_) {
            tx_active_ = false;
            if (tx_raw_.size() < 8 + 64 || tx_raw_[7] != 0xd5) fail("TX frame without preamble or too short");
            Bytes body(tx_raw_.begin() + 8, tx_raw_.end());
            if (crc32(body) != 0x2144df1cU) fail("TX frame with a bad FCS");
            body.resize(body.size() - 4);
            tx_frames_.push_back({body, tx_times_[8]});
        }
    }

    Vtunnel_mac_ps_test* m_;
    int64_t now_ = 0, sys_edge_ = 0;
    int64_t t_sys_rise_ = SYS_PHASE, t_sys_fall_ = SYS_PHASE + SYS_PERIOD / 2;
    int64_t t_rx_rise_ = 5 * FS_PER_NS + 1234567, t_rx_fall_ = NEVER;
    int64_t t_rx_data_rise_ = 5 * FS_PER_NS + 1234567 - RX_DATA_LEAD, t_rx_data_fall_ = NEVER;
    Symbol current_;
    std::deque<Symbol> rx_queue_;
    std::map<int, int64_t> rx_pin_;
    int next_tag_ = 0;
    std::array<Pending, 2> pending_{};
    std::array<bool, 2> phy_driving_{false, false}, phy_value_{true, true}, reset_level_{true, true};
    bool line_ = true;
    uint8_t rise_nibble_ = 0;
    bool rise_ctl_ = false, tx_active_ = false;
    int64_t rise_time_ = 0;
    Bytes tx_raw_;
    std::vector<int64_t> tx_times_;
    std::deque<std::pair<Bytes, int64_t>> tx_frames_;
};

std::string serve(Bench& bench, const std::string& line, bool* quit) {
    std::istringstream in(line);
    std::string command;
    in >> command;
    char out[64];
    if (command == "R") {
        std::string address;
        in >> address;
        uint32_t resp = 0;
        const uint32_t data = bench.read(static_cast<uint32_t>(std::stoul(address, nullptr, 16)), &resp);
        std::snprintf(out, sizeof out, "%08x %u", data, resp);
        return out;
    }
    if (command == "W") {
        std::string address, data;
        in >> address >> data;
        const uint32_t resp = bench.write(static_cast<uint32_t>(std::stoul(address, nullptr, 16)),
                                          static_cast<uint32_t>(std::stoul(data, nullptr, 16)));
        return std::to_string(resp);
    }
    if (command == "RX") {
        std::string frame;
        in >> frame;
        return std::to_string(bench.inject(unhex(frame)));
    }
    if (command == "RUN") {
        long cycles = 0;
        in >> cycles;
        for (long i = 0; i < cycles; ++i) bench.cycle();
        return "ok";
    }
    if (command == "NOW") return std::to_string(bench.now());
    if (command == "RXPIN") {
        int tag = -1;
        in >> tag;
        u128 value = 0;
        return bench.rx_pin(tag, &value) ? q32(value) : "none";
    }
    if (command == "TX") {
        Bytes frame;
        u128 value = 0;
        return bench.pop_tx(&frame, &value) ? hex(frame) + " " + q32(value) : "none";
    }
    if (command == "PHY") {
        size_t n = 0;
        std::string what;
        in >> n >> what;
        if (n >= bench.phys.size()) fail("no such PHY");
        dp83867::Model& phy = bench.phys[n];
        if (what == "CABLE") {
            int up = 0, leader = 0;
            std::string skew;
            in >> up >> leader >> skew;
            dp83867::Partner partner;
            partner.leader = leader != 0;
            partner.skew = static_cast<uint16_t>(std::stoul(skew, nullptr, 16));
            phy.set_cable(up != 0, partner);
            return "ok";
        }
        if (what == "BASIC" || what == "EXT") {
            std::string reg;
            in >> reg;
            const unsigned address = static_cast<unsigned>(std::stoul(reg, nullptr, 16));
            std::snprintf(out, sizeof out, "%04x", what == "BASIC" ? phy.basic(address) : phy.extended(address));
            return out;
        }
        if (what == "SWRESET") {
            int global = 0;
            in >> global;
            phy.software_reset(global != 0);
            return "ok";
        }
        if (what == "STATS") {
            std::snprintf(out, sizeof out, "%zu %" PRIu64 " %" PRIu64 " %" PRIu64, phy.errors.size(),
                          phy.ignored_frames, phy.unmodeled_writes, phy.hardware_resets);
            return out;
        }
    }
    if (command == "QUIT") {
        *quit = true;
        return "ok";
    }
    fail("unknown command: " + line);
}

}  // namespace

int main(int argc, char** argv) {
    Verilated::commandArgs(argc, argv);
    try {
        Bench bench;
        std::string line;
        bool quit = false;
        while (!quit && std::getline(std::cin, line)) {
            const std::string reply = serve(bench, line, &quit);
            if (bench.contentions) fail("MDIO bus contention");
            std::printf("%s\n", reply.c_str());
            std::fflush(stdout);
        }
        return 0;
    } catch (const std::exception& error) {
        std::printf("ERR %s\n", error.what());
        std::fflush(stdout);
        return 1;
    }
}
