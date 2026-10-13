#include "Vtunnel_multiflow.h"
#include "verilated.h"
#include "verilated_vcd_c.h"
#include <algorithm>
#include <array>
#include <cstdint>
#include <fstream>
#include <iostream>
#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

namespace {
constexpr uint64_t base = 96000;
constexpr uint64_t latency = 144;
uint64_t due(uint64_t sample) { return (sample * 6250 + 11) / 12; }
uint64_t instant(uint64_t sample) { return (sample * 31250 + 2) / 3; }
std::vector<uint8_t> unhex(const std::string& hex) {
    if (hex.size() % 2) throw std::runtime_error("odd hex length");
    std::vector<uint8_t> bytes;
    for (size_t i = 0; i < hex.size(); i += 2) bytes.push_back(static_cast<uint8_t>(std::stoul(hex.substr(i, 2), nullptr, 16)));
    return bytes;
}
struct Rx { uint64_t cycle, arrival; unsigned path, good, id; int drift; std::vector<uint8_t> bytes; };
struct Sample { int32_t data; unsigned channel, missing; uint64_t time; };
struct Fixture {
    uint64_t frames = 0; bool source = false;
    std::vector<Rx> rx;
    std::array<std::vector<std::vector<uint8_t>>, 4> tx;
    std::vector<int32_t> source_samples;
    std::vector<Sample> samples;
    std::array<std::array<uint32_t, 9>, 4> status{};
    std::array<uint32_t, 5> router{};
};
Fixture read(const char* path) {
    std::ifstream input(path); if (!input) throw std::runtime_error("fixture open failed");
    Fixture fixture; std::string line;
    while (std::getline(input, line)) {
        std::istringstream words(line); std::string command; words >> command;
        if (command == "PROFILE") { unsigned source; words >> fixture.frames >> source; fixture.source = source != 0; }
        else if (command == "RX") { Rx event{}; std::string hex; words >> event.cycle >> event.path >> event.good >> event.arrival >> event.id >> event.drift >> hex; event.bytes = unhex(hex); fixture.rx.push_back(event); }
        else if (command == "TX") { unsigned flow; std::string hex; words >> flow >> hex; fixture.tx.at(flow).push_back(unhex(hex)); }
        else if (command == "SOURCE") { int32_t value; words >> value; fixture.source_samples.push_back(value); }
        else if (command == "SAMPLE") { Sample sample{}; words >> sample.data >> sample.channel >> sample.time >> sample.missing; fixture.samples.push_back(sample); }
        else if (command == "ROUTER") { for (auto& value : fixture.router) words >> value; }
        else if (command == "STATUS") { unsigned flow; words >> flow; for (auto& value : fixture.status.at(flow)) words >> value; }
        else throw std::runtime_error("unknown fixture command: " + command);
        if (words.fail()) throw std::runtime_error("invalid fixture: " + line);
    }
    if (fixture.samples.size() != fixture.frames * 128 || (fixture.source && fixture.source_samples.size() != fixture.frames * 128)) throw std::runtime_error("fixture sample count mismatch");
    return fixture;
}
int32_t signed24(uint32_t value) { return static_cast<int32_t>((value & 0x800000U) ? (value | 0xff000000U) : value); }
void set_time(Vtunnel_multiflow& top, uint64_t ns) { top.now_ns[0] = static_cast<uint32_t>(ns); top.now_ns[1] = static_cast<uint32_t>(ns >> 32); top.now_ns[2] = 0; }
void set_arrival(Vtunnel_multiflow& top, uint64_t ns) { top.rx_arrival_ns[0] = static_cast<uint32_t>(ns); top.rx_arrival_ns[1] = static_cast<uint32_t>(ns >> 32); top.rx_arrival_ns[2] = 0; }
uint64_t arrival(const Vtunnel_multiflow& top) { return uint64_t{top.delivered_arrival_ns[0]} | (uint64_t{top.delivered_arrival_ns[1]} << 32); }
void check(bool condition, const std::string& reason) { if (!condition) throw std::runtime_error(reason); }
void simulate(const Fixture& fixture, bool stalls, const char* wave_path) {
    VerilatedContext context; context.traceEverOn(true);
    Vtunnel_multiflow top{&context}; VerilatedVcdC wave; top.trace(&wave, 2); wave.open(wave_path);
    uint64_t ticks = 0, recorded = 0, elapsed = 0, wave_window = 75000;
    auto edge = [&]() {
        const bool record = elapsed < 6000 || (elapsed >= wave_window && elapsed < wave_window + 6000);
        top.clk = 0; top.eval(); if (record) wave.dump(ticks); ticks += 10000;
        top.clk = 1; top.eval(); if (record) { wave.dump(ticks); ++recorded; } ticks += 10000; ++elapsed;
    };
    top.rst = 1; for (int i = 0; i < 4; ++i) edge(); top.rst = 0;
    set_time(top, instant(base)); top.cfg_valid = 1; edge(); top.cfg_valid = 0; edge(); check(!top.cfg_error, "config failed");
    top.source_valid = 1; top.source_channel = 128; top.source_last = 0; top.clk = 0; top.eval();
    check(!top.source_ready, "source out-of-range channel was accepted"); edge();
    top.source_channel = 127; top.source_last = 0; top.clk = 0; top.eval();
    check(!top.source_ready, "source wrong aggregate-last was accepted"); edge(); top.source_valid = 0;
    size_t rx_packet = 0, rx_byte = 0, source_index = 0, sample_index = 0;
    uint64_t present_index = 0, rx_bytes = 0, tx_bytes = 0, tx_packets = 0, sample_frames = 0;
    uint64_t max_rx_service = 0, rx_started = 0, max_present_service = 0, present_started = 0;
    uint64_t max_source_delay = 0, max_capture_delay = 0, missed_source_deadlines = 0, missed_capture_deadlines = 0;
    uint64_t ingress_backpressure = 0, source_backpressure = 0, simultaneous = 0, max_wait = 0;
    std::array<uint64_t, 4> wait_start{}, max_wait_flow{}, completed{};
    std::array<bool, 4> waiting{};
    std::array<size_t, 4> expected_packet{};
    unsigned packet_flow = 0; bool in_packet = false;
    std::vector<uint8_t> packet;
    uint64_t capture_origin = 0, end_cycle = 0, run_cycle = 0;
    unsigned max_prefix = 0, max_tx_pending = 0, max_capture_pending = 0, max_tx_banks = 0, max_ring = 0;
    bool held_tx = false; unsigned held_flow = 0, held_byte = 0, held_last = 0;
    for (uint64_t cycle = 0; cycle < 1200000; ++cycle) {
        run_cycle = cycle;
        if (!fixture.source && rx_packet == fixture.rx.size() && capture_origin == 0) { capture_origin = cycle + 16; wave_window = capture_origin + elapsed - cycle; }
        const bool capture_enabled = fixture.source || capture_origin != 0;
        const uint64_t relative = fixture.source ? cycle : (capture_enabled ? cycle - std::min(cycle, capture_origin) : 0);
        set_time(top, fixture.source ? instant(base) + cycle * 20 : (capture_enabled ? instant(base + latency) + relative * 20 : instant(base)));
        top.rx_valid = 0;
        if (rx_packet < fixture.rx.size() && cycle >= fixture.rx[rx_packet].cycle) {
            const auto& event = fixture.rx[rx_packet];
            top.rx_valid = !stalls || cycle % 97 >= 7;
            top.rx_data = event.bytes.at(rx_byte); top.rx_last = rx_byte + 1 == event.bytes.size();
            top.rx_path = event.path; top.rx_frame_ok = event.good;
            top.rx_packet_id = event.id + ((event.drift >= 0 && rx_byte >= static_cast<size_t>(event.drift)) ? 1000U : 0U);
            set_arrival(top, event.arrival);
        }
        top.source_valid = 0;
        if (source_index < fixture.source_samples.size() && cycle >= due(source_index / 128)) {
            top.source_valid = !stalls || cycle % 59 >= 4;
            top.source_data = static_cast<uint32_t>(fixture.source_samples[source_index]) & 0xffffffU;
            top.source_channel = static_cast<uint16_t>(source_index % 128);
            top.source_time = base + source_index / 128; top.source_last = source_index % 128 == 127;
        }
        const uint64_t present_due = fixture.source ? due(latency + present_index) : capture_origin + due(present_index);
        top.present_valid = capture_enabled && present_index < fixture.frames && cycle >= present_due;
        top.present_time = base + latency + present_index;
        top.sample_ready = !stalls || cycle % 43 >= 6;
        top.tx_ready = !stalls || cycle % 127 >= 15;
        top.clk = 0; top.eval();
        check(top.prefix_occupancy <= 8, "prefix occupancy exceeded bounded eight bytes");
        max_prefix = std::max(max_prefix, static_cast<unsigned>(top.prefix_occupancy));
        max_tx_banks = std::max(max_tx_banks, static_cast<unsigned>(__builtin_popcount(top.tx_bank_occupancy)));
        for (unsigned f = 0; f < 4; ++f) {
            const unsigned occupied = (top.ring_occupancy >> (6 * f)) & 63U;
            check(occupied <= 32, "ring occupancy exceeds 32 slots"); max_ring = std::max(max_ring, occupied);
        }
        max_tx_pending = std::max(max_tx_pending, static_cast<unsigned>(__builtin_popcount(top.tx_pending)));
        max_capture_pending = std::max(max_capture_pending, static_cast<unsigned>(__builtin_popcount(top.capture_pending)));
        if (held_tx) check(top.tx_valid && top.tx_flow == held_flow && top.tx_data == held_byte && top.tx_last == held_last, "TX metadata/byte changed under backpressure");
        held_tx = top.tx_valid && !top.tx_ready; held_flow = top.tx_flow; held_byte = top.tx_data; held_last = top.tx_last;
        for (unsigned f = 0; f < 4; ++f) {
            if ((top.tx_pending & (1U << f)) && !waiting[f] && (!in_packet || f != packet_flow)) { waiting[f] = true; wait_start[f] = cycle; }
        }
        if (top.rx_valid && !top.rx_ready) ++ingress_backpressure;
        if (top.source_valid && !top.source_ready) ++source_backpressure;
        const bool rx_accept = top.rx_valid && top.rx_ready;
        const bool source_accept = top.source_valid && top.source_ready;
        const bool capture_accept = top.sample_valid && top.sample_ready;
        const bool tx_accept = top.tx_valid && top.tx_ready;
        if (rx_accept && source_accept && capture_accept && tx_accept) ++simultaneous;
        if (rx_accept) {
            if (rx_byte == 0) rx_started = cycle;
            ++rx_byte; ++rx_bytes;
            if (rx_byte == fixture.rx[rx_packet].bytes.size()) { max_rx_service = std::max(max_rx_service, cycle - rx_started + 1); ++rx_packet; rx_byte = 0; }
        }
        // This is the router's immutable first-byte identity, visible while replaying/streaming.
        if (top.prefix_occupancy == 8 && rx_packet < fixture.rx.size()) {
            const auto& event = fixture.rx[rx_packet];
            check(top.delivered_packet_id == event.id && arrival(top) == event.arrival && top.delivered_path == event.path, "router packet metadata identity mismatch");
        }
        if (source_accept) {
            if (source_index % 128 == 0) max_source_delay = std::max(max_source_delay, cycle - due(source_index / 128));
            if (source_index % 128 == 127 && cycle >= due(source_index / 128 + 1)) ++missed_source_deadlines;
            ++source_index;
        }
        if (top.present_valid && top.present_ready) { present_started = cycle; ++present_index; }
        if (capture_accept) {
            check(sample_index < fixture.samples.size(), "unexpected capture sample");
            const auto& expected = fixture.samples[sample_index];
            check(signed24(top.sample_data) == expected.data && top.sample_channel == expected.channel && top.sample_time == expected.time && top.sample_missing == expected.missing && top.sample_last == (expected.channel == 127), "capture expected sample/channel/time/missing/last mismatch at " + std::to_string(sample_index));
            ++sample_index;
            if (expected.channel == 127) {
                max_present_service = std::max(max_present_service, cycle - present_started + 1);
                const uint64_t deadline = fixture.source ? due(latency + sample_frames + 1) : capture_origin + due(sample_frames + 1);
                if (cycle >= deadline) { ++missed_capture_deadlines; max_capture_delay = std::max(max_capture_delay, cycle - deadline + 1); }
                ++sample_frames;
            }
        }
        if (tx_accept) {
            const unsigned flow = top.tx_flow;
            if (!in_packet) {
                packet_flow = flow; in_packet = true;
                check(waiting[flow], "TX flow was never pending");
                const uint64_t waited = cycle - wait_start[flow];
                max_wait = std::max(max_wait, waited); max_wait_flow[flow] = std::max(max_wait_flow[flow], waited); waiting[flow] = false;
            }
            check(flow == packet_flow, "routing packet interleaved between flows");
            check(expected_packet[flow] < fixture.tx[flow].size(), "unexpected TX packet");
            const auto& expected = fixture.tx[flow][expected_packet[flow]];
            check(packet.size() < expected.size() && top.tx_data == expected[packet.size()] && top.tx_last == (packet.size() + 1 == expected.size()), "TX expected byte/last mismatch");
            packet.push_back(top.tx_data); ++tx_bytes;
            if (top.tx_last) { ++expected_packet[flow]; ++completed[flow]; ++tx_packets; packet.clear(); in_packet = false; }
        }
        edge();
        bool tx_done = true; for (unsigned f = 0; f < 4; ++f) tx_done = tx_done && expected_packet[f] == fixture.tx[f].size();
        if (rx_packet == fixture.rx.size() && source_index == fixture.source_samples.size() && sample_index == fixture.samples.size() && tx_done) { end_cycle = cycle; break; }
    }
    check(end_cycle != 0, "simulation finite-duration timeout at " + std::to_string(run_cycle));
    check(!fixture.source || (simultaneous > 0 && max_wait <= 6250), "fairness/service budget or simultaneous activity failed");
    check(missed_source_deadlines == 0 && missed_capture_deadlines == 0, "scheduled source/presentation exceeded frame deadlines");
    for (int i = 0; i < 16; ++i) { top.rx_valid = 0; top.source_valid = 0; top.present_valid = 0; edge(); }
    const std::array<uint32_t, 5> router{top.routed_count, top.unknown_count, top.refused_count, top.metadata_count, top.ingress_completed};
    check(router == fixture.router, "router counter mismatch");
    for (unsigned f = 0; f < 4; ++f) {
        const std::array<uint32_t, 9> status{top.received[f], top.duplicates[f], top.late[f], top.lost[f], top.invalid[f], top.unknown[f], top.generation[f], top.mismatch[f], top.tx_errors[f]};
        check(status == fixture.status[f], "counter mismatch flow " + std::to_string(f));
        std::cout << "FLOW flow=" << f << " received=" << top.received[f] << " tx_packets=" << completed[f] << " max_tx_banks=" << max_tx_banks << " max_ring=" << max_ring << " max_wait=" << max_wait_flow[f] << '\n';
    }
    wave.close();
    std::cout << "PASS MULTIFLOW rx_packets=" << rx_packet << " rx_bytes=" << rx_bytes << " source_samples=" << source_index << " capture_samples=" << sample_index << " tx_bytes=" << tx_bytes << " tx_packets=" << tx_packets << " cycles=" << end_cycle << " wave_cycles=" << recorded << " simultaneous=" << simultaneous << " max_prefix=" << max_prefix << " max_tx_pending=" << max_tx_pending << " max_capture_pending=" << max_capture_pending << " max_tx_banks=" << max_tx_banks << " max_ring=" << max_ring << " max_wait=" << max_wait << " max_rx_service=" << max_rx_service << " max_present_service=" << max_present_service << " max_source_start_delay=" << max_source_delay << " capture_late_cycles=" << max_capture_delay << " missed_source_deadlines=" << missed_source_deadlines << " missed_capture_deadlines=" << missed_capture_deadlines << " source_interface_refusals=2 ingress_backpressure=" << ingress_backpressure << " source_backpressure=" << source_backpressure << '\n';
}
}
int main(int argc, char** argv) {
    try {
        if (argc != 4) throw std::runtime_error("usage: DRIVER TRACE STALLS WAVE");
        simulate(read(argv[1]), std::string(argv[2]) == "1", argv[3]); return 0;
    } catch (const std::exception& error) { std::cerr << "FAIL " << error.what() << '\n'; return 1; }
}
