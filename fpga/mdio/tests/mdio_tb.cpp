// Verilator bench of tunnel_mdio against two DP83867 MDIO models
// (dp83867_model.h) on one open-drain bus. Time is in femtoseconds. The PHY
// output for the next bit changes PHY_DELAY after each MDC rising edge
// (SNLS484J section 6.8, T1: 0..10 ns). The bench checks the bus timing of
// every bit (MDC period, setup and hold of station-driven bits, no two
// drivers), the AXI contract, and every operation against the models.
#include "Vtunnel_mdio.h"
#include "verilated.h"

#include "dp83867_model.h"

#include <array>
#include <cinttypes>
#include <cstdint>
#include <cstdio>
#include <limits>
#include <stdexcept>
#include <string>
#include <vector>

namespace {

constexpr int64_t FS_PER_NS = 1000000;
constexpr int64_t HALF_PERIOD = 4 * FS_PER_NS;  // 125 MHz
constexpr int64_t NEVER = std::numeric_limits<int64_t>::max();
constexpr uint32_t OKAY = 0, SLVERR = 2;
constexpr unsigned PHY_A = 1, PHY_B = 3, ABSENT = 7;
constexpr int64_t SETUP_MIN = 10 * FS_PER_NS, HOLD_MIN = 10 * FS_PER_NS;  // T2, T3
constexpr int64_t MDC_PERIOD_MIN = 40 * FS_PER_NS;                       // T4: 25 MHz

// Register offsets (README.md).
constexpr uint32_t ID = 0x000, ABI = 0x004, SHAPE = 0x008, DIVIDER = 0x00c, PHY_RESET = 0x010;
constexpr uint32_t STATUS = 0x014, COMMAND = 0x018, EXT_ADDRESS = 0x01c, RESULT = 0x020;
constexpr uint32_t OP_READ = 0, OP_WRITE = 1, OP_EXT_READ = 2, OP_EXT_WRITE = 3;

struct Fail : std::runtime_error {
    using std::runtime_error::runtime_error;
};
[[noreturn]] void fail(const std::string& message) { throw Fail(message); }
void check(bool condition, const std::string& message) {
    if (!condition) fail(message);
}
std::string hex(uint32_t value) {
    char text[16];
    std::snprintf(text, sizeof text, "0x%04x", value);
    return text;
}

struct Pending {
    int64_t at = NEVER;
    bool driving = false, value = true;
};

class Bench {
public:
    explicit Bench(std::string mutation) : mutation_(std::move(mutation)) {
        m_ = new Vtunnel_mdio;
        m_->phy_int_n = 3;
        m_->mdio_i = 1;
        m_->eval();
    }
    ~Bench() { delete m_; }
    Bench(const Bench&) = delete;
    Bench& operator=(const Bench&) = delete;

    std::array<dp83867::Model, 2> phys{dp83867::Model(PHY_A, 0x0035), dp83867::Model(PHY_B, 0x0077)};
    int64_t phy_delay = 10 * FS_PER_NS;
    uint64_t mdc_rises = 0, setup_checks = 0, axi_checks = 0, operations = 0, no_responses = 0;
    int64_t min_setup = NEVER, min_hold = NEVER, min_period = NEVER, last_period = 0;

    int64_t now() const { return now_; }

    void reset() {
        m_->rst = 1;
        for (int i = 0; i < 4; ++i) cycle();
        m_->rst = 0;
        cycle();
        sync_reset_pins();
    }

    // ---- Time ----
    void step() {
        int64_t t = next_clk_;
        for (const Pending& p : pending_) t = std::min(t, p.at);
        now_ = t;
        for (size_t i = 0; i < phys.size(); ++i) {
            if (pending_[i].at == t) {
                phy_driving_[i] = pending_[i].driving;
                phy_value_[i] = pending_[i].value;
                pending_[i].at = NEVER;
            }
        }
        bool rose = false;
        if (next_clk_ == t) {
            m_->clk = !m_->clk;
            rose = m_->clk;
            next_clk_ += HALF_PERIOD;
        }
        resolve();
        const bool mdc_before = m_->mdc, o_before = m_->mdio_o, t_before = m_->mdio_t;
        m_->eval();
        if (m_->mdio_o != o_before || m_->mdio_t != t_before) master_changed();
        if (m_->mdc && !mdc_before) mdc_rise();
        resolve();
        m_->eval();
        if (rose) {
            sync_reset_pins();
            ++cycles_;
        }
    }
    void cycle() {
        const uint64_t start = cycles_;
        while (cycles_ == start) step();
    }
    void cycles(int n) {
        for (int i = 0; i < n; ++i) cycle();
    }
    void run_for(int64_t fs) {
        const int64_t end = now_ + fs;
        while (now_ < end) step();
    }

    // ---- AXI4-Lite ----
    uint32_t read(uint32_t address, uint32_t expect_resp = OKAY) {
        m_->s_axi_araddr = address;
        m_->s_axi_arvalid = 1;
        for (bool accepted = false; !accepted;) {
            accepted = m_->s_axi_arready;
            cycle();
        }
        m_->s_axi_arvalid = 0;
        m_->s_axi_rready = 1;
        while (!m_->s_axi_rvalid) cycle();
        const uint32_t data = m_->s_axi_rdata, resp = m_->s_axi_rresp;
        cycle();
        m_->s_axi_rready = 0;
        check(resp == expect_resp, "read " + hex(address) + " resp " + std::to_string(resp));
        if (resp != OKAY) check(data == 0, "SLVERR read data is not zero");
        ++axi_checks;
        return data;
    }
    void write(uint32_t address, uint32_t data, uint32_t expect_resp = OKAY, uint32_t strobe = 0xf) {
        m_->s_axi_awaddr = address;
        m_->s_axi_awvalid = 1;
        m_->s_axi_wdata = data;
        m_->s_axi_wstrb = strobe;
        m_->s_axi_wvalid = 1;
        bool aw = false, w = false;
        while (!aw || !w) {
            const bool aw_now = m_->s_axi_awvalid && m_->s_axi_awready;
            const bool w_now = m_->s_axi_wvalid && m_->s_axi_wready;
            cycle();
            if (aw_now) { aw = true; m_->s_axi_awvalid = 0; }
            if (w_now) { w = true; m_->s_axi_wvalid = 0; }
        }
        m_->s_axi_bready = 1;
        while (!m_->s_axi_bvalid) cycle();
        const uint32_t resp = m_->s_axi_bresp;
        cycle();
        m_->s_axi_bready = 0;
        check(resp == expect_resp, "write " + hex(address) + "=" + hex(data) + " resp " + std::to_string(resp));
        ++axi_checks;
    }

    // ---- MDIO operations ----
    static uint32_t command(uint32_t op, unsigned phy, unsigned reg, uint16_t data) {
        return (op << 26) | (phy << 21) | (reg << 16) | data;
    }
    uint32_t wait_done() {
        uint32_t status = 0;
        for (int guard = 0;; ++guard) {
            status = read(STATUS);
            if (!(status & 1U)) break;
            check(guard < 100000, "MDIO command did not finish");
            cycles(16);
        }
        check(status & 2U, "done not set after a command");
        ++operations;
        return status;
    }
    uint16_t read_reg(unsigned phy, unsigned reg, bool expect_response = true) {
        write(COMMAND, command(OP_READ, phy, reg, 0));
        return result(expect_response);
    }
    void write_reg(unsigned phy, unsigned reg, uint16_t value) {
        write(COMMAND, command(OP_WRITE, phy, reg, value));
        wait_done();
    }
    uint16_t read_ext(unsigned phy, uint16_t reg, bool expect_response = true) {
        write(EXT_ADDRESS, reg);
        write(COMMAND, command(OP_EXT_READ, phy, 0, 0));
        return result(expect_response);
    }
    void write_ext(unsigned phy, uint16_t reg, uint16_t value) {
        write(EXT_ADDRESS, reg);
        write(COMMAND, command(OP_EXT_WRITE, phy, 0, value));
        wait_done();
    }
    uint16_t result(bool expect_response) {
        const uint32_t status = wait_done();
        const bool answered = !(status & 4U);
        check(answered == expect_response, std::string("no_response is ") + (answered ? "0" : "1"));
        if (!answered) ++no_responses;
        const uint32_t value = read(RESULT);
        check(value <= 0xffff, "result above 16 bits");
        if (!answered) check(value == 0xffff, "an unanswered read is not 0xffff");
        return static_cast<uint16_t>(value);
    }

    dp83867::Model& phy(unsigned address) { return phys[address == PHY_A ? 0 : 1]; }
    void set_interrupt(unsigned index, bool asserted) {
        if (asserted) m_->phy_int_n &= static_cast<uint8_t>(~(1U << index));
        else m_->phy_int_n |= static_cast<uint8_t>(1U << index);
    }
    bool phy_reset_pin(unsigned index) const { return (m_->phy_reset_n >> index) & 1U; }
    bool mutation(const char* name) const { return mutation_ == name; }

private:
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
        check(drivers <= 1, "MDIO bus contention at " + std::to_string(now_ / FS_PER_NS) + " ns");
        m_->mdio_i = line;
        line_ = line;
    }
    void master_changed() {
        if (last_rise_ != NEVER && !m_->mdio_t) {
            const int64_t hold = now_ - last_rise_;
            min_hold = std::min(min_hold, hold);
            check(hold >= HOLD_MIN, "MDIO hold " + std::to_string(hold) + " fs after MDC rise");
        }
        last_master_change_ = now_;
    }
    void mdc_rise() {
        ++mdc_rises;
        if (last_rise_ != NEVER) {
            last_period = now_ - last_rise_;
            min_period = std::min(min_period, last_period);
            check(last_period >= MDC_PERIOD_MIN, "MDC above 25 MHz");
        }
        if (!m_->mdio_t) {
            const int64_t setup = now_ - last_master_change_;
            min_setup = std::min(min_setup, setup);
            check(setup >= SETUP_MIN, "MDIO setup " + std::to_string(setup) + " fs before MDC rise");
            ++setup_checks;
        }
        last_rise_ = now_;
        for (size_t i = 0; i < phys.size(); ++i) {
            phys[i].mdc_rise(line_, now_);
            const bool driving = phys[i].driving(), value = phys[i].output();
            // Mutation: model a PHY that releases MDIO one bit late.
            if (mutation("late-release") && i == 0 && phy_driving_[i] && !driving) continue;
            if (driving != phy_driving_[i] || value != phy_value_[i])
                pending_[i] = {now_ + phy_delay, driving, value};
        }
    }
    void sync_reset_pins() {
        for (size_t i = 0; i < phys.size(); ++i) {
            const bool level = phy_reset_pin(static_cast<unsigned>(i));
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

    Vtunnel_mdio* m_;
    std::string mutation_;
    int64_t now_ = 0, next_clk_ = HALF_PERIOD;
    uint64_t cycles_ = 0;
    std::array<Pending, 2> pending_{};
    std::array<bool, 2> phy_driving_{false, false}, phy_value_{true, true}, reset_level_{true, true};
    bool line_ = true;
    int64_t last_rise_ = NEVER, last_master_change_ = 0;
};

// Basic registers whose MDIO read must equal the model's value.
constexpr std::array<unsigned, 13> BASIC = {0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x09,
                                            0x0a, 0x0d, 0x0e, 0x10, 0x11, 0x1f};

void axi_contract(Bench& b) {
    check(b.read(ID) == 0x544d4449, "ID");
    check(b.read(ABI) == 0x00010000, "ABI");
    check(b.read(SHAPE) == ((2U << 16) | 3U), "PHYS / minimum divider");
    check(b.read(DIVIDER) == 25, "default divider (2.5 MHz)");
    check(b.read(PHY_RESET) == 3, "PHYs are held in reset after FPGA reset");
    check(!b.phy_reset_pin(0) && !b.phy_reset_pin(1), "reset pins not low");
    b.read(COMMAND, SLVERR);
    b.read(0x024, SLVERR);
    b.read(0x002, SLVERR);
    b.write(ID, 0, SLVERR);
    b.write(RESULT, 0, SLVERR);
    b.write(0x100, 0, SLVERR);
    b.write(DIVIDER, 2, SLVERR);
    b.write(DIVIDER, 1024, SLVERR);
    b.write(DIVIDER, 10, SLVERR, 0x3);
    b.write(PHY_RESET, 4, SLVERR);
    b.write(EXT_ADDRESS, 0x10000, SLVERR);
    b.write(COMMAND, 1U << 28, SLVERR);
    b.write(COMMAND, Bench::command(OP_EXT_READ, PHY_A, 1, 0), SLVERR);
    check(b.read(DIVIDER) == 25 && b.read(PHY_RESET) == 3 && b.read(EXT_ADDRESS) == 0 &&
              b.read(STATUS) == 0,
          "a refused write changed state");
    // A command while one runs is refused and changes nothing.
    b.write(COMMAND, Bench::command(OP_READ, PHY_A, 2, 0));
    b.write(COMMAND, Bench::command(OP_READ, PHY_A, 3, 0), SLVERR);
    b.write(DIVIDER, 30, SLVERR);
    b.write(EXT_ADDRESS, 0x32, SLVERR);
    check(b.read(STATUS) & 1U, "busy not set");
    b.wait_done();
    check(b.read(DIVIDER) == 25 && b.read(EXT_ADDRESS) == 0, "a refused busy write changed state");
}

void reset_and_settle(Bench& b) {
    // In reset: no PHY answers.
    const uint64_t ignored = b.phy(PHY_A).ignored_frames;
    b.read_reg(PHY_A, 0x02, false);
    b.write(PHY_RESET, 0);
    check(b.phy_reset_pin(0) && b.phy_reset_pin(1), "reset pins not released");
    // Within T1 (195 us) the PHY does not answer.
    b.read_reg(PHY_A, 0x02, false);
    check(b.phy(PHY_A).ignored_frames == ignored + 2, "the model did not see the frames in reset and settle");
    b.run_for(dp83867::SETTLE_FS);
    const uint16_t expect_id1 = b.mutation("phy-id") ? 0x2001 : 0x2000;
    for (unsigned address : {PHY_A, PHY_B}) {
        check(b.read_reg(address, 0x02) == expect_id1, "PHYIDR1 of PHY " + std::to_string(address));
        check(b.read_reg(address, 0x03) == 0xa231, "PHYIDR2 of PHY " + std::to_string(address));
    }
    b.read_reg(ABSENT, 0x02, false);
}

void basic_access(Bench& b) {
    for (unsigned address : {PHY_A, PHY_B}) {
        for (unsigned reg : BASIC) {
            const uint16_t value = b.read_reg(address, reg);
            check(value == b.phy(address).basic(reg) || reg == 0x01,
                  "register " + hex(reg) + " read " + hex(value));
        }
        check(b.read_reg(address, 0x01) == 0x7949, "BMSR without link");
    }
    // A write changes only the writable bits; the other PHY does not change.
    b.write_reg(PHY_A, 0x04, 0xffff);
    check(b.phy(PHY_A).basic(0x04) == 0xbdff, "ANAR writable mask");
    check(b.phy(PHY_B).basic(0x04) == 0x01e1, "the other PHY changed");
    b.write_reg(PHY_A, 0x04, 0x0001);
    check(b.read_reg(PHY_A, 0x04) == 0x0001, "ANAR readback");
    b.write_reg(PHY_A, 0x02, 0x1234);
    check(b.read_reg(PHY_A, 0x02) == 0x2000, "PHYIDR1 is read-only");
    // A write to an absent address completes; Clause 22 has no write acknowledgement.
    b.write_reg(ABSENT, 0x04, 0x0001);
}

void extended_access(Bench& b) {
    dp83867::Model& a = b.phy(PHY_A);
    check(b.read_ext(PHY_A, 0x0032) == 0x00d3, "RGMIICTL reset value");
    check(b.read_ext(PHY_A, 0x0086) == 0x0035, "RGMIIDCTL strap value (PHY A)");
    check(b.read_ext(PHY_B, 0x0086) == 0x0077, "RGMIIDCTL strap value (PHY B)");
    a.frames.clear();
    b.write_ext(PHY_A, 0x0032, 0x00d2);
    const std::vector<dp83867::Frame> expect = {
        {false, PHY_A, 0x0d, 0x001f}, {false, PHY_A, 0x0e, 0x0032},
        {false, PHY_A, 0x0d, 0x401f}, {false, PHY_A, 0x0e, 0x00d2}};
    check(a.frames.size() == expect.size(), "extended write is not four frames");
    for (size_t i = 0; i < expect.size(); ++i) {
        const dp83867::Frame& f = a.frames[i];
        check(f.read == expect[i].read && f.phy == expect[i].phy && f.reg == expect[i].reg &&
                  f.data == expect[i].data,
              "extended frame " + std::to_string(i) + " is reg " + hex(f.reg) + "=" + hex(f.data));
    }
    check(a.extended(0x0032) == 0x00d2, "RGMIICTL write");
    b.write_ext(PHY_A, 0x0086, 0x0075);
    check(a.extended(0x0086) == 0x0075 && b.read_ext(PHY_A, 0x0086) == 0x0075, "RGMIIDCTL write");
    check(b.phy(PHY_B).extended(0x0032) == 0x00d3, "the other PHY changed");
    // A basic register through the indirect path.
    check(b.read_ext(PHY_A, 0x0002) == 0x2000, "PHYIDR1 through REGCR/ADDAR");
    // The model leaves REGCR in data mode after an extended access.
    check(b.read_reg(PHY_A, 0x0d) == 0x401f, "REGCR after an extended access");
    b.read_ext(ABSENT, 0x0032, false);
}

void resets(Bench& b) {
    dp83867::Model& a = b.phy(PHY_A);
    // IEEE reset: basic registers only (section 7.5.5.2).
    b.write_reg(PHY_A, 0x00, 0x8000);
    check(a.ieee_resets == 1, "BMCR reset not seen");
    check(b.read_reg(PHY_A, 0x04) == 0x01e1, "ANAR after BMCR reset");
    check(b.read_ext(PHY_A, 0x0032) == 0x00d2, "BMCR reset changed an extended register");
    // Global reset: all registers (section 7.5.5.3).
    b.write_reg(PHY_A, 0x1f, 0x8000);
    check(a.global_resets == 1, "CTRL reset not seen");
    check(b.read_ext(PHY_A, 0x0032) == 0x00d3 && b.read_ext(PHY_A, 0x0086) == 0x0035,
          "extended registers after CTRL reset");
    // Hardware reset of PHY B only, through its reset output.
    b.write_ext(PHY_B, 0x0032, 0x00d2);
    b.write(PHY_RESET, 2);
    check(b.phy_reset_pin(0) && !b.phy_reset_pin(1), "PHY B reset pin");
    b.cycles(200);  // > 1 us pulse (section 6.7, T4)
    b.write(PHY_RESET, 0);
    b.read_reg(PHY_B, 0x02, false);
    check(b.read_reg(PHY_A, 0x02) == 0x2000, "PHY A stopped answering during PHY B's reset");
    b.run_for(dp83867::SETTLE_FS);
    check(b.read_ext(PHY_B, 0x0032) == 0x00d3, "RGMIICTL after hardware reset");
}

void link_status(Bench& b) {
    dp83867::Model& a = b.phy(PHY_A);
    a.set_cable(true, dp83867::Partner{});
    check(b.read_reg(PHY_A, 0x11) == 0xac02, "PHYSTS at 1000 full duplex");
    check(b.read_reg(PHY_A, 0x01) == 0x7969, "BMSR first read latches the link");
    check(b.read_reg(PHY_A, 0x01) == 0x796d, "BMSR link up");
    a.set_cable(false, dp83867::Partner{});
    check(b.read_reg(PHY_A, 0x11) == 0x0002, "PHYSTS without link");
    b.set_interrupt(1, true);
    b.cycles(4);
    check(((b.read(STATUS) >> 8) & 3U) == 2, "interrupt of PHY B");
    b.set_interrupt(1, false);
    b.cycles(4);
    check(((b.read(STATUS) >> 8) & 3U) == 0, "interrupt cleared");
}

// Every divider class and both ends of the PHY output delay window.
void speeds(Bench& b) {
    struct Case { uint32_t divider; int64_t delay_ns; };
    for (const Case c : {Case{3, 0}, Case{3, 10}, Case{25, 0}, Case{1023, 10}}) {
        b.write(DIVIDER, c.divider);
        b.phy_delay = c.delay_ns * FS_PER_NS;
        check(b.read_reg(PHY_A, 0x03) == 0xa231, "PHYIDR2 at divider " + std::to_string(c.divider));
        check(b.read_ext(PHY_B, 0x0086) == 0x0077, "RGMIIDCTL at divider " + std::to_string(c.divider));
        check(b.last_period == static_cast<int64_t>(c.divider) * 2 * 2 * HALF_PERIOD,
              "MDC period at divider " + std::to_string(c.divider));
    }
    b.write(DIVIDER, 25);
    b.phy_delay = 10 * FS_PER_NS;
}

}  // namespace

int main(int argc, char** argv) {
    Verilated::commandArgs(argc, argv);
    const std::string mutation = argc > 1 ? argv[1] : "";
    try {
        Bench b(mutation);
        b.reset();
        int scenarios = 0;
        for (auto* scenario : {axi_contract, reset_and_settle, basic_access, extended_access, resets,
                               link_status, speeds}) {
            scenario(b);
            ++scenarios;
        }
        uint64_t frames = 0, errors = 0, unmodeled = 0, short_preambles = 0;
        for (const dp83867::Model& phy : b.phys) {
            frames += phy.frames.size();
            errors += phy.errors.size();
            unmodeled += phy.unmodeled_writes;
            short_preambles += phy.short_preambles;
        }
        check(errors == 0, "a PHY model saw a protocol error");
        check(unmodeled == 0 && short_preambles == 0, "unmodeled writes or short preambles");
        std::printf("PASS mdio scenarios=%d operations=%" PRIu64 " phy_frames=%" PRIu64 " axi_checks=%" PRIu64
                    " no_responses=%" PRIu64 " mdc_rises=%" PRIu64 " setup_checks=%" PRIu64
                    " min_setup_ps=%" PRId64 " min_hold_ps=%" PRId64 " min_period_ps=%" PRId64 "\n",
                    scenarios, b.operations, frames, b.axi_checks, b.no_responses, b.mdc_rises, b.setup_checks,
                    b.min_setup / 1000, b.min_hold / 1000, b.min_period / 1000);
        return 0;
    } catch (const Fail& error) {
        std::printf("FAIL %s\n", error.what());
        return 1;
    }
}
