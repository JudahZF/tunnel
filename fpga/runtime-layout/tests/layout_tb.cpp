#include "Vtunnel_runtime_layout.h"
#include "verilated.h"
#include "verilated_vcd_c.h"

#include <array>
#include <cstdint>
#include <deque>
#include <fstream>
#include <functional>
#include <iostream>
#include <optional>
#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

using Wide = unsigned __int128;
// VCD defaults to 1 ps; show a 50 MHz fabric tick. PTP time is injected
// separately by TIME commands; this is not a physical timing qualification.
constexpr uint64_t HALF_CYCLE_PS = 10000;
constexpr uint64_t MAX_WAVE_CYCLES = 16000;
Wide number(const std::string& value) {
    Wide result = 0;
    for (char digit : value) {
        if (digit < '0' || digit > '9') throw std::runtime_error("invalid wide integer");
        result = result * 10 + static_cast<unsigned>(digit - '0');
    }
    return result;
}
void wide(VlWide<3>& target, Wide value) {
    target[0] = static_cast<uint32_t>(value);
    target[1] = static_cast<uint32_t>(value >> 32);
    target[2] = static_cast<uint32_t>(value >> 64);
}
std::vector<uint8_t> bytes(const std::string& value) {
    if (value == "-") return {};
    if (value.size() % 2 != 0) throw std::runtime_error("odd hex string");
    std::vector<uint8_t> result;
    for (size_t i = 0; i < value.size(); i += 2)
        result.push_back(static_cast<uint8_t>(std::stoul(value.substr(i, 2), nullptr, 16)));
    return result;
}
int32_t signed_sample(uint32_t value) {
    value &= 0xffffffU;
    return (value & 0x800000U) ? static_cast<int32_t>(value) - 0x1000000 : static_cast<int32_t>(value);
}
struct Sample {
    int32_t data;
    uint16_t channel;
    uint64_t time;
    bool last, missing;
    bool operator==(const Sample&) const = default;
};
struct Beat { bool rx, source, present, config, capture; Sample sample; };
class Bench {
public:
    Vtunnel_runtime_layout dut;
    VerilatedVcdC trace;
    bool stalls, consume = false, tx_hold = false, wave = false;
    uint64_t cycles = 0, checks = 0, held_checks = 0, rx_bytes = 0, configs = 0;
    uint64_t source_samples = 0, capture_samples = 0, tx_bytes = 0, tx_packets = 0, wave_cycles = 0;
    std::string scenario;
    std::optional<Sample> held_sample;
    std::optional<std::pair<uint8_t, bool>> held_byte;
    std::vector<uint8_t> pending;
    std::deque<std::vector<uint8_t>> completed;
    explicit Bench(bool stalled) : stalls(stalled) { dut.trace(&trace, 3); }
    Sample sample() const { return {signed_sample(dut.sample_data), dut.sample_channel,
        dut.sample_time, bool(dut.sample_last), bool(dut.sample_missing)}; }
    void require(bool condition, const std::string& reason) {
        ++checks;
        if (!condition) throw std::runtime_error(scenario + ": " + reason + " cycle=" + std::to_string(cycles));
    }
    Beat tick() {
        dut.clk = 0;
        dut.tx_ready = !tx_hold && (!stalls || (cycles % 7 != 0 && cycles % 11 != 0));
        dut.sample_ready = consume && (!stalls || cycles % 5 != 0);
        dut.eval();
        if (wave && wave_cycles < MAX_WAVE_CYCLES) trace.dump(2 * cycles * HALF_CYCLE_PS);
        if (dut.rst || dut.clock_step) { held_sample.reset(); held_byte.reset(); }
        else {
            if (held_sample) { require(dut.sample_valid && sample() == *held_sample, "held capture changed"); ++held_checks; }
            if (held_byte && dut.time_valid) {
                require(dut.tx_valid && std::pair{uint8_t(dut.tx_data), bool(dut.tx_last)} == *held_byte, "held TX changed"); ++held_checks;
            }
        }
        Beat beat{bool(dut.rx_valid && dut.rx_ready), bool(dut.tx_sample_valid && dut.tx_sample_ready),
            bool(dut.present_valid && dut.present_ready), bool(dut.cfg_valid && dut.cfg_ready),
            bool(dut.sample_valid && dut.sample_ready), sample()};
        if (beat.rx && !dut.rx_empty) ++rx_bytes;
        if (beat.source) ++source_samples;
        if (beat.config) ++configs;
        if (beat.capture) ++capture_samples;
        if (!dut.rst && !dut.clock_step && dut.tx_valid && dut.tx_ready) {
            pending.push_back(dut.tx_data); ++tx_bytes;
            if (dut.tx_last) { completed.push_back(pending); pending.clear(); ++tx_packets; }
        }
        held_sample = dut.sample_valid && !dut.sample_ready ? std::optional{sample()} : std::nullopt;
        held_byte = dut.tx_valid && !dut.tx_ready ? std::optional{std::pair{uint8_t(dut.tx_data), bool(dut.tx_last)}} : std::nullopt;
        dut.clk = 1; dut.eval();
        if (wave && wave_cycles < MAX_WAVE_CYCLES) { trace.dump((2 * cycles + 1) * HALF_CYCLE_PS); ++wave_cycles; }
        ++cycles;
        return beat;
    }
    void idle(unsigned count = 1) { for (unsigned i = 0; i < count; ++i) tick(); }
    void until(const std::function<bool(const Beat&)>& predicate, const std::string& reason) {
        for (unsigned i = 0; i < 20000; ++i) if (predicate(tick())) return;
        throw std::runtime_error(scenario + ": timeout " + reason);
    }
    void reset(const std::string& name) {
        scenario = name; consume = false; tx_hold = false;
        dut.cfg_valid = 0; dut.rx_valid = 0; dut.tx_sample_valid = 0; dut.present_valid = 0;
        dut.clock_step = 0; dut.rst = 1; dut.time_valid = 1; wide(dut.now_ns, 0);
        pending.clear(); completed.clear(); idle(4); dut.rst = 0; idle(4);
    }
    void source(uint64_t time, int32_t value, uint16_t channel, bool last) {
        dut.tx_sample_time = time; dut.tx_sample_data = static_cast<uint32_t>(value) & 0xffffffU;
        dut.tx_sample_channel = channel; dut.tx_sample_last = last; dut.tx_sample_valid = 1;
        until([](const Beat& b) { return b.source; }, "source"); dut.tx_sample_valid = 0;
        if (stalls) idle(3);
    }
    void receive(const std::vector<uint8_t>& packet, bool complete, bool good, Wide arrival) {
        wide(dut.rx_arrival_ns, arrival); dut.rx_path = 0; dut.rx_frame_ok = good;
        const size_t length = packet.empty() ? 1 : packet.size();
        for (size_t i = 0; i < length; ++i) {
            dut.rx_valid = 1; dut.rx_data = packet.empty() ? 0 : packet[i];
            dut.rx_empty = packet.empty(); dut.rx_last = complete && i + 1 == length;
            until([](const Beat& b) { return b.rx; }, "RX"); dut.rx_valid = 0;
            if (stalls) idle(2);
        }
        dut.rx_empty = 0; dut.rx_last = 0;
        if (complete) idle(128);
    }
    void capture(uint64_t time, const std::array<int32_t, 2>& expected,
        const std::array<bool, 2>& missing, bool hold) {
        consume = false; dut.present_time = time; dut.present_valid = 1;
        until([](const Beat& b) { return b.present; }, "present request"); dut.present_valid = 0;
        if (hold) {
            until([&](const Beat&) { return bool(dut.sample_valid); }, "held output");
            require(sample() == Sample{expected[0], 0, time, false, missing[0]}, "capture expected held first sample");
            idle(23); return;
        }
        consume = true;
        for (uint16_t channel = 0; channel < 2; ++channel) {
            until([&](const Beat& b) {
                if (!b.capture) return false;
                require(b.sample == Sample{expected[channel], channel, time, channel == 1, missing[channel]}, "capture expected sample channel=" + std::to_string(channel) + " time=" + std::to_string(time) + " expected=" + std::to_string(expected[channel]) + " actual=" + std::to_string(b.sample.data) + " actual-channel=" + std::to_string(b.sample.channel) + " missing=" + std::to_string(b.sample.missing));
                return true;
            }, "capture");
        }
        consume = false;
    }
};
int main(int argc, char** argv) {
    try {
        if (argc != 4) throw std::runtime_error("usage: layout_tb TRACE STALLS WAVE");
        Verilated::commandArgs(argc, argv); Verilated::traceEverOn(true);
        Bench bench(std::string(argv[2]) == "1");
        std::ifstream input(argv[1]); if (!input) throw std::runtime_error("cannot open trace");
        std::string line;
        uint64_t scenarios = 0, status = 0, captures = 0, held = 0, sources = 0, packets = 0, steps = 0, old = 0;
        unsigned config_count = 0;
        while (std::getline(input, line)) {
            std::istringstream fields(line); std::string command; fields >> command;
            if (command == "RESET") {
                std::string name; fields >> name;
                bench.reset(name); ++scenarios; config_count = 0;
                if (name == "invalid-time-cannot-retire-old-map-before-clock-step") {
                    bench.trace.open(argv[3]); bench.wave = true;
                }
            } else if (command == "TIME") {
                std::string ns; unsigned valid; fields >> ns >> valid;
                wide(bench.dut.now_ns, number(ns)); bench.dut.time_valid = valid; bench.idle(256);
            } else if (command == "CFG") {
                uint32_t flow, rate; uint16_t generation, sink0, sink1, channels;
                uint64_t at; unsigned latency, n, accepted;
                fields >> flow >> generation >> at >> latency >> sink0 >> sink1 >> channels >> n >> rate >> accepted;
                bench.dut.cfg_flow_id = flow; bench.dut.cfg_generation = generation; bench.dut.cfg_activate = at;
                bench.dut.cfg_latency = latency; bench.dut.cfg_sink0 = sink0; bench.dut.cfg_sink1 = sink1;
                bench.dut.cfg_channels = channels; bench.dut.cfg_packet_samples = n; bench.dut.cfg_rate_hz = rate;
                bench.dut.cfg_valid = 1;
                bench.until([](const Beat& b) { return b.config; }, "config");
                bench.require(bool(bench.dut.cfg_error) == !bool(accepted), "configuration disposition");
                config_count += accepted; bench.require(bench.dut.configuration_count == config_count, "configuration mutated on refusal");
                bench.dut.cfg_valid = 0; bench.idle(3);
            } else if (command == "RX") {
                std::string at, hex; unsigned good; fields >> at >> good >> hex;
                bench.receive(bytes(hex), true, good != 0, number(at)); ++packets;
            } else if (command == "PREFIX") {
                std::string hex; fields >> hex; bench.receive(bytes(hex), false, true, 0);
            } else if (command == "PRESENT" || command == "HOLD") {
                uint64_t time; std::array<int32_t, 2> expected{}; std::array<unsigned, 2> missing{};
                fields >> time >> expected[0] >> missing[0] >> expected[1] >> missing[1];
                bench.capture(time, expected, {missing[0] != 0, missing[1] != 0}, command == "HOLD");
                if (command == "HOLD") ++held; else ++captures;
            } else if (command == "SOURCE") {
                uint64_t time; int32_t first, second; fields >> time >> first >> second;
                bench.source(time, first, 0, false); bench.source(time, second, 1, true); ++sources;
            } else if (command == "PARTIAL") {
                uint64_t time; int32_t value; fields >> time >> value; bench.source(time, value, 0, false);
            } else if (command == "DATAGRAM") {
                std::string hex; fields >> hex;
                bench.until([&](const Beat&) { return !bench.completed.empty(); }, "TX datagram");
                bench.require(bench.completed.front() == bytes(hex), "TX expected datagram bytes/generation/source order"); bench.completed.pop_front();
            } else if (command == "TX_HOLD") {
                unsigned value; fields >> value; bench.tx_hold = value != 0;
            } else if (command == "STEP") {
                bench.dut.clock_step = 1; bench.tick(); bench.dut.clock_step = 0;
                bench.pending.clear(); bench.held_sample.reset(); bench.held_byte.reset(); bench.idle(3); ++steps;
                bench.require(!bench.dut.sample_valid && !bench.dut.tx_valid && bench.dut.present_ready && bench.dut.rx_ready, "clock-step flush");
            } else if (command == "STATUS") {
                bench.idle(256);
                const std::array<uint32_t, 9> actual{bench.dut.received_count, bench.dut.duplicate_count,
                    bench.dut.late_count, bench.dut.lost_count, bench.dut.invalid_count, bench.dut.unknown_flow_count,
                    bench.dut.wrong_generation_count, bench.dut.path_mismatch_count, bench.dut.tx_error_count};
                for (size_t i = 0; i < actual.size(); ++i) {
                    uint32_t expected; fields >> expected;
                    bench.require(actual[i] == expected, "counter mismatch index=" + std::to_string(i) +
                        " expected=" + std::to_string(expected) + " actual=" + std::to_string(actual[i]));
                }
                ++status;
            } else if (command == "OLD") {
                bench.idle(256); unsigned retired; uint32_t lost; fields >> retired >> lost;
                bench.require(bool(bench.dut.old_retired) == bool(retired), "old map retirement");
                bench.require(bench.dut.old_lost_count == lost, "old segment phantom loss or end boundary"); ++old;
            } else if (command == "END") {
                bench.idle(256); bench.require(bench.pending.empty() && bench.completed.empty(), "unexpected TX output");
            } else throw std::runtime_error("unknown trace command: " + line);
            if (!fields) throw std::runtime_error("invalid trace line: " + line);
        }
        bench.trace.close(); bench.dut.final();
        std::cout << "PASS bounded runtime layouts scenarios=" << scenarios << " configs=" << bench.configs
            << " rx_packets=" << packets << " rx_bytes=" << bench.rx_bytes << " capture_frames=" << captures
            << " held_frames=" << held << " source_frames=" << sources << " source_samples=" << bench.source_samples
            << " capture_samples=" << bench.capture_samples << " tx_packets=" << bench.tx_packets << " tx_bytes=" << bench.tx_bytes
            << " status_snapshots=" << status << " old_segment_snapshots=" << old << " clock_steps=" << steps
            << " cycles=" << bench.cycles << " checks=" << bench.checks << " held_checks=" << bench.held_checks
            << " wave_cycles=" << bench.wave_cycles << '\n';
        return 0;
    } catch (const std::exception& error) { std::cerr << "FAIL " << error.what() << '\n'; return 1; }
}
