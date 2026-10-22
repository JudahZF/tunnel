// Co-simulation server: the Verilated PS clock bridge (tunnel_clock_axi with
// tunnel_disciplined_clock and tunnel_clock_pps, REF_HZ 125 MHz) driven by
// the Rust driver (crates/tunnel-host/src/ptp/fabric) over stdin/stdout.
//
// One command per line; each reply is one line ("ERR ..." ends the run):
//   R <addr>          -> <data> <resp>     AXI read
//   W <addr> <data>   -> <resp>            AXI write (WSTRB 0xf)
//   RUN <cycles>      -> ok
//   CYCLE             -> <reference cycles since reset>
//   TIME              -> <seconds> <ns> <fraction> <time_valid>   live reading now
//   PPS               -> <seconds> <ns> <fraction> <high cycles> | none
//                        the next PPS pin pulse: the reading at its rising
//                        edge and how many cycles it stayed high
//   STATS             -> COSIM-CLOCK key=value ...
//   QUIT
//
// Every cycle the server checks the pin against the rule of
// tunnel_clock_pps.sv, from the live readings and the PPS register writes
// that it carried out, and at each rise that the edge is 1 to 2 increments
// after the second. COSIM_MUTATION=pps-late reports each rise one cycle
// late, so that the Rust check of the edge record must fail.
#include "Vtunnel_clock_axi.h"
#include "verilated.h"

#include <cinttypes>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <deque>
#include <iostream>
#include <sstream>
#include <stdexcept>
#include <string>

namespace {

using u128 = unsigned __int128;
constexpr uint64_t NS_PER_SECOND = 1000000000ULL;

struct Fail : std::runtime_error {
    using std::runtime_error::runtime_error;
};
[[noreturn]] void fail(const std::string& message) { throw Fail(message); }

bool mutation(const char* name) {
    const char* value = std::getenv("COSIM_MUTATION");
    return value != nullptr && std::string(value) == name;
}

struct Reading {
    uint64_t seconds = 0;
    uint32_t ns = 0, fraction = 0;
    bool valid = false, step = false;
    // Whole time in 2^-32 ns.
    u128 q32() const {
        return ((static_cast<u128>(seconds) * NS_PER_SECOND + ns) << 32) | fraction;
    }
};

struct Pulse {
    Reading rise;
    uint64_t high = 0;
    bool done = false;
};

class Bench {
public:
    Bench() {
        m_ = new Vtunnel_clock_axi;
        m_->aresetn = 0;
        for (int i = 0; i < 4; ++i) cycle();
        m_->aresetn = 1;
        cycle();
        cycles_ = 0;
    }
    ~Bench() { delete m_; }
    Bench(const Bench&) = delete;
    Bench& operator=(const Bench&) = delete;

    void cycle() {
        m_->clk = 0;
        m_->eval();
        m_->clk = 1;
        m_->eval();
        ++cycles_;
        check();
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
        ++reads;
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
        ++writes;
        // The PPS configuration that the RTL now holds, for the checker.
        if (resp == 0 && address == 0x140) enable_ = data & 1;
        if (resp == 0 && address == 0x144) width_ = data;
        return resp;
    }

    Reading live() const {
        Reading r;
        r.seconds = m_->seconds;
        r.ns = m_->nanoseconds;
        r.fraction = m_->fraction;
        r.valid = m_->time_valid;
        r.step = m_->clock_step;
        return r;
    }

    uint64_t cycles() const { return cycles_; }

    bool next_pulse(Pulse* pulse) {
        if (pulses_.empty() || !pulses_.front().done) return false;
        *pulse = pulses_.front();
        pulses_.pop_front();
        return true;
    }

    uint64_t reads = 0, writes = 0, rises = 0, checked = 0;

private:
    // The rule of tunnel_clock_pps.sv: the pin of this cycle from the
    // previous cycle's reading and configuration.
    void check() {
        const Reading now = live();
        const bool pin = m_->pps;
        if (have_last_) {
            bool expect = pin_;
            const bool boundary = last_.seconds != before_.seconds && !last_.step && have_before_;
            if (!last_enable_ || !last_.valid || last_.step) expect = false;
            else if (boundary) expect = true;
            else if (last_.ns >= last_width_) expect = false;
            if (expect != pin) {
                fail("PPS pin " + std::to_string(pin) + " at cycle " + std::to_string(cycles_) +
                     ", rule says " + std::to_string(expect));
            }
            ++checked;
            if (pin && !pin_) {
                // Rising edge: this cycle's reading is the edge time.
                ++rises;
                if (!now.step) {
                    const u128 inc = now.q32() - last_.q32();
                    const u128 second = static_cast<u128>(now.seconds) * NS_PER_SECOND << 32;
                    const u128 lag = now.q32() - second;
                    if (lag < inc || lag >= 2 * inc) fail("PPS edge not 1 to 2 increments after the second");
                }
                Pulse pulse;
                pulse.rise = now;
                pulses_.push_back(pulse);
                late_ = mutation("pps-late");
            } else if (late_ && pin) {
                pulses_.back().rise = now;
                late_ = false;
            }
            if (pin) ++pulses_.back().high;
            if (!pin && pin_) pulses_.back().done = true;
        }
        have_before_ = have_last_;
        before_ = last_;
        last_ = now;
        have_last_ = true;
        pin_ = pin;
        last_enable_ = enable_;
        last_width_ = width_;
    }

    Vtunnel_clock_axi* m_;
    uint64_t cycles_ = 0;
    Reading last_, before_;
    bool have_last_ = false, have_before_ = false, pin_ = false, late_ = false;
    bool enable_ = false, last_enable_ = false;
    uint32_t width_ = 100000000, last_width_ = 100000000;
    std::deque<Pulse> pulses_;
};

std::string serve(Bench& bench, const std::string& line, bool* quit) {
    std::istringstream in(line);
    std::string command;
    in >> command;
    char out[160];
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
        return std::to_string(bench.write(static_cast<uint32_t>(std::stoul(address, nullptr, 16)),
                                          static_cast<uint32_t>(std::stoul(data, nullptr, 16))));
    }
    if (command == "RUN") {
        long cycles = 0;
        in >> cycles;
        for (long i = 0; i < cycles; ++i) bench.cycle();
        return "ok";
    }
    if (command == "CYCLE") return std::to_string(bench.cycles());
    if (command == "TIME") {
        const Reading r = bench.live();
        std::snprintf(out, sizeof out, "%" PRIu64 " %u %u %d", r.seconds, r.ns, r.fraction, r.valid ? 1 : 0);
        return out;
    }
    if (command == "PPS") {
        Pulse pulse;
        if (!bench.next_pulse(&pulse)) return "none";
        std::snprintf(out, sizeof out, "%" PRIu64 " %u %u %" PRIu64, pulse.rise.seconds, pulse.rise.ns,
                      pulse.rise.fraction, pulse.high);
        return out;
    }
    if (command == "STATS") {
        std::snprintf(out, sizeof out, "COSIM-CLOCK cycles=%" PRIu64 " reads=%" PRIu64 " writes=%" PRIu64
                      " pps_rises=%" PRIu64 " pps_checked=%" PRIu64,
                      bench.cycles(), bench.reads, bench.writes, bench.rises, bench.checked);
        return out;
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
