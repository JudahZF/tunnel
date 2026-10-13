// Expectations are produced by tunnel-fpga-time-oracle's public Rust APIs.
#include "Vtunnel_time_convert.h"
#include "verilated.h"
#if VM_TRACE
#include "verilated_vcd_c.h"
#endif

#include <cstdint>
#include <fstream>
#include <iostream>
#include <sstream>
#include <stdexcept>
#include <string>

struct Result {
    uint8_t error;
    uint64_t media, seconds;
    uint32_t nanos;
    bool operator==(const Result &) const = default;
};

class Driver {
    Vtunnel_time_convert dut;
    const bool stalls;
    uint64_t cycles = 0, conversions = 0, stalled_cycles = 0, longest_latency = 0;
    std::string id = "reset";
#if VM_TRACE
    VerilatedVcdC waveform;
    bool wave_open = false;
    uint64_t wave_limit = 0;
#endif
    [[noreturn]] void fail(const std::string &reason) const {
        throw std::runtime_error(id + " at cycle " + std::to_string(cycles) + ": " + reason);
    }
    Result result() const { return {static_cast<uint8_t>(dut.rsp_error), dut.rsp_media, dut.rsp_seconds, dut.rsp_nanoseconds}; }
    bool tick() {
        dut.clk = 0; dut.eval();
#if VM_TRACE
        if (wave_open && cycles < wave_limit) waveform.dump(cycles * 2);
#endif
        const bool accepted = dut.req_valid && dut.req_ready;
        dut.clk = 1; dut.eval();
#if VM_TRACE
        if (wave_open && cycles < wave_limit) waveform.dump(cycles * 2 + 1);
#endif
        ++cycles;
        return accepted;
    }
    void reset() {
        dut.req_valid = 0; dut.rsp_ready = 0; dut.rst = 1;
        tick(); tick(); dut.rst = 0; tick();
        if (dut.rsp_valid || !dut.req_ready) fail("reset did not cancel the conversion");
    }
    void check(const Result &expected) const {
        if (!dut.rsp_valid || !(result() == expected)) {
            const auto actual = result();
            std::ostringstream message;
            message << "conversion mismatch expected error=" << unsigned(expected.error)
                    << " media=" << expected.media << " seconds=" << expected.seconds << " ns=" << expected.nanos
                    << "; actual valid=" << unsigned(dut.rsp_valid) << " error=" << unsigned(actual.error)
                    << " media=" << actual.media << " seconds=" << actual.seconds << " ns=" << actual.nanos;
            fail(message.str());
        }
    }
public:
    Driver(bool enable_stalls, const std::string &wave_path, uint64_t wave_max) : stalls(enable_stalls) {
#if VM_TRACE
        if (!wave_path.empty()) {
            dut.trace(&waveform, 3); waveform.open(wave_path.c_str());
            if (!waveform.isOpen()) throw std::runtime_error("cannot open waveform " + wave_path);
            wave_open = true; wave_limit = wave_max;
        }
#else
        if (!wave_path.empty()) throw std::runtime_error("waveform requires --trace build");
        (void)wave_max;
#endif
        dut.rst = 0; dut.req_valid = 0; dut.rsp_ready = 0;
        reset();
        // Cancel each direction while its serial divider is active.
        for (unsigned op = 0; op < 2; ++op) {
            dut.req_op = op; dut.req_rate_96k = 1;
            dut.req_seconds = 1790000000; dut.req_nanoseconds = 999999999;
            dut.req_media = UINT64_MAX; dut.req_valid = 1;
            if (!tick()) fail("request was not accepted before reset test");
            dut.req_valid = 0;
            for (unsigned cycle = 0; cycle < 17; ++cycle) tick();
            reset();
            for (unsigned cycle = 0; cycle < 132; ++cycle) {
                tick(); if (dut.rsp_valid) fail("cancelled response escaped reset");
            }
        }
    }
    void run(const std::string &path) {
        std::ifstream fixture(path);
        if (!fixture) throw std::runtime_error("cannot open fixture " + path);
        std::string line;
        if (!std::getline(fixture, line) || line != "FORMAT TIME 1") fail("invalid format");
        bool ended = false;
        while (std::getline(fixture, line)) {
            if (line == "END") { ended = true; break; }
            std::istringstream input(line);
            std::string command;
            unsigned op = 0, rate = 0, error = 0;
            uint64_t seconds = 0, media = 0;
            uint32_t nanos = 0;
            Result expected{};
            if (!(input >> command >> id >> op >> rate >> seconds >> nanos >> media >> error
                        >> expected.media >> expected.seconds >> expected.nanos) || command != "CONVERT"
                || op > 1 || (rate != 48000 && rate != 96000) || error > 2) fail("malformed conversion fixture");
            expected.error = static_cast<uint8_t>(error);
            std::string extra; if (input >> extra) fail("extra conversion fixture fields");
            dut.req_valid = 1; dut.req_op = op; dut.req_rate_96k = rate == 96000;
            dut.req_seconds = seconds; dut.req_nanoseconds = nanos; dut.req_media = media;
            dut.rsp_ready = 0;
            if (!tick()) fail("idle converter did not accept request");
            const auto started = cycles;
            dut.req_valid = 0;
            // Change all operands while busy: the accepted request owns them.
            dut.req_op = !op; dut.req_rate_96k = rate != 96000;
            dut.req_seconds = UINT64_MAX; dut.req_nanoseconds = UINT32_MAX; dut.req_media = 0;
            while (!dut.rsp_valid) {
                if (cycles - started > 130) fail("bounded conversion latency exceeded");
                if (dut.req_ready) fail("converter accepted another request while busy");
                tick();
            }
            const auto latency = cycles - started;
            if (latency > longest_latency) longest_latency = latency;
            check(expected);
            if (stalls) {
                // A held result blocks another command and remains stable.
                dut.req_valid = 1;
                for (unsigned stall = 0; stall < 1 + conversions % 13; ++stall) {
                    dut.clk = 0; dut.eval();
                    if (dut.req_ready) fail("held response did not block a new command");
                    tick(); check(expected); ++stalled_cycles;
                }
                dut.req_valid = 0;
            }
            dut.rsp_ready = 1; tick(); dut.rsp_ready = 0;
            if (dut.rsp_valid) fail("response did not retire after handshake");
            ++conversions;
        }
        if (!ended || conversions == 0) fail("incomplete time fixture");
        while (std::getline(fixture, line)) if (!line.empty()) fail("trailing records after END");
        dut.final();
#if VM_TRACE
        if (wave_open) waveform.close();
#endif
        std::cout << "PASS TIME " << (stalls ? "stalled" : "continuous") << " conversions=" << conversions
                  << " reset_cancellations=2 max_latency=" << longest_latency
                  << " stalled_cycles=" << stalled_cycles << " cycles=" << cycles << std::endl;
    }
};

int main(int argc, char **argv) {
    Verilated::commandArgs(argc, argv);
    if ((argc != 3 && argc != 5) || (std::string(argv[2]) != "0" && std::string(argv[2]) != "1")) {
        std::cerr << "usage: Vtunnel_time_convert TRACE STALLS=0|1 [VCD MAX_CYCLES]\n"; return 2;
    }
    try {
        const std::string wave_path = argc == 5 ? argv[3] : "";
        const auto wave_max = argc == 5 ? std::stoull(argv[4]) : 0;
        if (!wave_path.empty() && (wave_max == 0 || wave_max > 1000000)) throw std::runtime_error("wave cycles must be 1..1000000");
#if VM_TRACE
        Verilated::traceEverOn(!wave_path.empty());
#endif
        Driver(std::string(argv[2]) == "1", wave_path, wave_max).run(argv[1]);
    } catch (const std::exception &error) { std::cerr << "FAIL " << error.what() << std::endl; return 1; }
    return 0;
}
