#include "Vtunnel_net_tx.h"
#include "verilated.h"
#include <array>
#include <cstdint>
#include <deque>
#include <fstream>
#include <iostream>
#include <sstream>
#include <stdexcept>
#include <string>
#include <tuple>
#include <vector>

#ifndef TEST_SLOTS
#error TEST_SLOTS required
#endif

using Bytes = std::vector<uint8_t>;
static void require(bool ok, const std::string& message) { if (!ok) throw std::runtime_error(message); }
static Bytes unhex(const std::string& s) {
    if (s == "-") return {};
    require(s.size() % 2 == 0, "odd hex fixture");
    Bytes data;
    for (size_t i = 0; i < s.size(); i += 2) data.push_back(static_cast<uint8_t>(std::stoul(s.substr(i, 2), nullptr, 16)));
    return data;
}
struct Case {
    std::string name;
    uint32_t id = 0, epoch = 0, expected_epoch = 0;
    uint64_t time = 0, src_mac = 0, dst_mac = 0;
    uint32_t high = 0, src_ip = 0, dst_ip = 0;
    unsigned src_port = 0, dst_port = 0, dscp = 0, multicast = 0, zero = 0, tagged = 0, tci = 0, path = 0;
    Bytes payload, frame;
};
static std::vector<Case> load(const std::string& path) {
    std::ifstream file(path);
    require(file.good(), "open fixture");
    std::vector<Case> cases;
    std::string line;
    while (std::getline(file, line)) {
        Case c; std::string payload, frame;
        std::istringstream s(line);
        s >> c.name >> c.id >> c.time >> c.high >> std::hex >> c.src_mac >> c.dst_mac >> c.src_ip >> c.dst_ip >> std::dec
          >> c.src_port >> c.dst_port >> c.dscp >> c.multicast >> c.zero >> c.tagged >> c.tci >> c.path >> c.epoch >> payload >> frame;
        require(!s.fail(), "parse fixture");
        c.expected_epoch = c.epoch;
        if (s.peek() != std::char_traits<char>::eof()) s >> c.expected_epoch;
        c.payload = unhex(payload); c.frame = unhex(frame); cases.push_back(c);
    }
    require(!cases.empty(), "empty corpus");
    return cases;
}
struct Expected { Case c; size_t offset = 0; };
using Held = std::tuple<unsigned, unsigned, unsigned, uint32_t, uint32_t, unsigned, uint32_t, uint32_t, uint32_t>;
class Driver {
public:
    Vtunnel_net_tx d;
    bool stalled;
    bool block = false;
    uint64_t ticks = 0, bytes = 0, frames = 0, inputs = 0, diagnostics = 0, cfg_errors = 0, full_cycles = 0, simultaneous = 0;
    uint32_t accepted = 0, rejected = 0, sent = 0;
    std::deque<Expected> expected;
    std::deque<std::pair<uint32_t, unsigned>> rejects;
    bool held = false;
    Held previous{};
    explicit Driver(bool stalls) : stalled(stalls) { d.clk = 0; d.eval(); reset(); }
    Held output() const { return {d.mac_data, d.mac_last, d.mac_frame_length, d.mac_packet_id, d.mac_epoch, d.mac_path,
        d.mac_time_ns[0], d.mac_time_ns[1], d.mac_time_ns[2]}; }
    bool tick() {
        d.clk = 0;
        d.mac_ready = !block && (!stalled || ticks % 29 < 19);
        d.eval();
        const bool flush = d.rst || d.clock_step;
        if (flush) {
            require(!d.mac_valid && !d.reject_valid && !d.tx_ready && !d.cfg_ready, "flush must suppress handshakes immediately");
            held = false;
        } else {
            if (held) require(d.mac_valid && previous == output(), "stalled frame data/metadata changed");
            if (d.mac_valid) {
                require(!expected.empty(), "partial or uncommitted frame reached MAC");
                auto& e = expected.front();
                require(d.mac_data == e.c.frame.at(e.offset), "frame byte mismatch: " + e.c.name + " offset=" + std::to_string(e.offset));
                require(d.mac_last == (e.offset + 1 == e.c.frame.size()), "frame last mismatch");
                require(d.mac_frame_length == e.c.frame.size() && d.mac_packet_id == e.c.id && d.mac_epoch == e.c.expected_epoch && d.mac_path == e.c.path &&
                    d.mac_time_ns[0] == static_cast<uint32_t>(e.c.time) && d.mac_time_ns[1] == static_cast<uint32_t>(e.c.time >> 32) && d.mac_time_ns[2] == e.c.high,
                    "output metadata mismatch");
                if (d.mac_ready) { ++bytes; ++e.offset; if (d.mac_last) { ++frames; ++sent; expected.pop_front(); } }
            }
            held = d.mac_valid && !d.mac_ready; previous = output();
        }
        const bool transfer = d.tx_valid && d.tx_ready;
        const bool pop = !flush && d.mac_valid && d.mac_ready && d.mac_last;
        if (transfer) {
            ++inputs;
            if (d.tx_last) {
                if (rejects.empty()) ++accepted;
                else ++rejected;
                if (pop) ++simultaneous;
            }
        }
        if (d.tx_valid && !d.tx_ready && !flush && !d.tx_abort) ++full_cycles;
        if (d.tx_abort && !rejects.empty() && !flush) ++rejected;
        d.clk = 1; d.eval(); ++ticks;
        if (d.reject_valid) {
            require(!rejects.empty(), "unexpected reject");
            require(d.reject_packet_id == rejects.front().first && d.reject_reason == rejects.front().second, "reject identity/reason mismatch");
            rejects.pop_front(); ++diagnostics;
        }
        if (d.cfg_error) ++cfg_errors;
        require(d.accepted_count == accepted && d.rejected_count == rejected && d.sent_count == sent, "cumulative counter mismatch");
        return transfer;
    }
    void reset() {
        expected.clear(); rejects.clear(); accepted = rejected = sent = 0;
        d.rst = 1; d.clock_step = 0; d.tx_valid = 0; d.tx_abort = 0; d.cfg_valid = 0; tick(); d.rst = 0;
    }
    void config_inputs(const Case& c) {
        d.cfg_src_mac = c.src_mac; d.cfg_dst_mac = c.dst_mac; d.cfg_src_ip = c.src_ip; d.cfg_dst_ip = c.dst_ip;
        d.cfg_src_port = c.src_port; d.cfg_dst_port = c.dst_port; d.cfg_dscp = c.dscp; d.cfg_multicast = c.multicast;
        d.cfg_resolved = 1; d.cfg_udp_zero = c.zero; d.cfg_tagged = c.tagged; d.cfg_vlan_tci = c.tci; d.cfg_path = c.path; d.cfg_epoch = c.epoch;
    }
    void config(const Case& c, bool invalid = false) {
        config_inputs(c);
        d.cfg_valid = 1; tick(); require(static_cast<bool>(d.cfg_error) == invalid, "config verdict mismatch"); d.cfg_valid = 0;
    }
    void set_identity(const Case& c) { d.tx_packet_id = c.id; d.tx_time_ns[0] = static_cast<uint32_t>(c.time); d.tx_time_ns[1] = static_cast<uint32_t>(c.time >> 32); d.tx_time_ns[2] = c.high; }
    void byte(uint8_t value, bool last, bool empty = false) {
        d.tx_valid = 1; d.tx_data = value; d.tx_last = last; d.tx_empty = empty;
        for (unsigned timeout = 0; timeout < 200000; ++timeout) { if (tick()) { d.tx_valid = 0; return; } }
        throw std::runtime_error("input timeout");
    }
    void send(const Case& c, unsigned reason = 0) {
        set_identity(c);
        auto commit = [&]() { if (reason) rejects.emplace_back(c.id, reason); else expected.push_back({c, 0}); };
        if (c.payload.empty()) { commit(); byte(0xa5, true, true); }
        else for (size_t i = 0; i < c.payload.size(); ++i) {
            const bool last = i + 1 == c.payload.size();
            if (last) commit();
            byte(c.payload[i], last);
        }
    }
    void drain() {
        for (unsigned timeout = 0; timeout < 500000; ++timeout) {
            tick(); if (expected.empty() && !d.mac_valid) { require(rejects.empty(), "pending reject"); return; }
        }
        throw std::runtime_error("output timeout");
    }
    void abort(uint32_t id, bool active) {
        d.tx_valid = 0; d.tx_abort = 1;
        if (active) rejects.emplace_back(id, 4);
        tick(); d.tx_abort = 0;
    }
    void step() {
        d.clk = 0; d.eval(); const bool was_active = d.mac_valid;
        expected.clear(); rejects.clear(); d.clock_step = 1; d.eval();
        require(!d.mac_valid && static_cast<bool>(d.mac_abort) == was_active, "MAC flush abort contract");
        tick(); d.clock_step = 0;
    }
};

static unsigned scenarios(Driver& t, const std::vector<Case>& cases) {
    const Case base = cases.back();
    const Case alternate = cases.at(137);
    unsigned count = 0;
    auto start = [&]() { ++count; t.reset(); t.config(base); };
    // Complete network-valid frames, arbitrary config changes while output drains.
    for (const auto& c : cases) { t.config(c); t.send(c); }
    t.drain();
    ++count; t.reset(); t.send(base, 1); t.drain();
    for (const size_t size : {1473U, 4096U}) { start(); auto over = base; over.payload.resize(size, 255); t.send(over, 2); t.drain(); }
    start(); t.set_identity(base); t.byte(1, false); t.rejects.emplace_back(base.id, 3); t.byte(0, true, true); t.drain();
    start(); t.set_identity(base); t.byte(0, false, true); t.rejects.emplace_back(base.id, 3); t.byte(1, true); t.drain();
    start(); t.block = true; t.send(base); t.set_identity(alternate); t.byte(0x42, false); t.abort(alternate.id, true); t.block = false; t.drain();
    start(); t.abort(base.id, false); t.send(base); t.drain();
    start(); t.set_identity(base); for (unsigned i = 0; i < 1600; ++i) t.byte(0xff, false); t.abort(base.id, true); t.send(base); t.drain();
    start(); t.set_identity(base); t.byte(1, false); t.step(); t.send(base); t.drain();
    start(); t.block = true; t.send(base); for (unsigned i = 0; i < 80; ++i) t.tick(); t.step(); t.block = false; t.send(base); t.drain();
    start(); t.set_identity(base); t.byte(1, false); t.reset(); t.send(base, 1); t.config(base); t.send(base); t.drain();
    start(); t.block = true; t.send(base); t.set_identity(base); t.byte(base.payload[0], false); t.config(alternate);
    t.expected.push_back({base, 0});
    for (size_t i = 1; i < base.payload.size(); ++i) { t.d.tx_packet_id ^= 0x1234; t.d.tx_time_ns[2] ^= 1; t.byte(base.payload[i], i + 1 == base.payload.size()); }
    t.block = false; t.send(alternate); t.drain();
    start(); for (unsigned i = 0; i < 12; ++i) {
        auto bad = base;
        switch (i) {
            case 0: bad.src_mac = 0; break; case 1: bad.src_mac |= uint64_t{1} << 40; break;
            case 2: bad.src_ip = 0; break; case 3: bad.src_ip = 0xef000001; break;
            case 4: bad.src_port = 0; break; case 5: bad.dst_port = 0; break;
            case 6: bad.dst_mac |= uint64_t{1} << 40; break; case 7: bad.dst_ip = 0xef000001; break;
            case 8: bad.tagged = 1; bad.tci = 0; break; case 9: bad.tagged = 1; bad.tci = 4095; break;
            case 10: bad.multicast = 1; bad.dst_ip = 0xef54802a; break;
            default: bad.multicast = 1; bad.dst_ip = 0xee54802a; bad.dst_mac = 0x01005e54802a; break;
        }
        t.config(bad, true); t.send(base); t.drain();
    }
    start(); t.config(base); t.d.cfg_resolved = 0; t.d.cfg_valid = 1; t.tick(); require(t.d.cfg_error, "unresolved unicast accepted"); t.d.cfg_valid = 0; t.send(base); t.drain();
    start(); t.block = true; for (unsigned i = 0; i < TEST_SLOTS; ++i) t.send(base);
    t.set_identity(base); t.d.tx_valid = 1; t.d.tx_last = 0; t.d.tx_empty = 0; t.d.tx_data = base.payload[0];
    for (unsigned i = 0; i < 40; ++i) require(!t.tick(), "full bank failed backpressure");
    t.block = false; t.expected.push_back({base, 0});
    while (!t.tick()) {} t.d.tx_valid = 0;
    for (size_t i = 1; i < base.payload.size(); ++i) t.byte(base.payload[i], i + 1 == base.payload.size());
    t.drain();
    start();
    // No-gap mixed burst with fixed configuration and alternating MTU/minimum.
    const Case small = cases.at(0), big = cases.at(128);
    for (unsigned i = 0; i < 64; ++i) { const auto& c = i % 2 ? big : small; t.send(c); }
    t.drain();
    start(); for (unsigned i = 0; i < 64; ++i) t.send(base); t.drain();
    // A configuration and the first byte on one edge use the previous config.
    start(); t.config_inputs(alternate); t.d.cfg_valid = 1; t.set_identity(base);
    t.expected.push_back({base, 0}); t.byte(base.payload[0], false); t.d.cfg_valid = 0;
    for (size_t i = 1; i < base.payload.size(); ++i) t.byte(base.payload[i], i + 1 == base.payload.size());
    t.send(alternate); t.drain();
    ++count; t.reset(); t.set_identity(base); t.byte(base.payload[0], false); t.config(base);
    t.rejects.emplace_back(base.id, 1);
    for (size_t i = 1; i < base.payload.size(); ++i) t.byte(base.payload[i], i + 1 == base.payload.size());
    t.send(base); t.drain();
    // Reset after a nonempty prefix has already transferred to the MAC.
    start(); t.send(base);
    while (t.expected.front().offset < 10) t.tick();
    t.reset(); t.config(base); t.send(base); t.drain();
    // A clock step also aborts an already transferred MAC prefix.
    start(); t.send(base);
    while (t.expected.front().offset < 10) t.tick();
    t.step(); t.send(base); t.drain();
    // Force output-last and input-last on the same rising edge.
    start(); t.block = true; t.send(base); t.set_identity(base); t.expected.push_back({base, 0});
    for (size_t i = 0; i + 1 < base.payload.size(); ++i) t.byte(base.payload[i], false);
    t.block = false;
    while (true) { t.d.clk = 0; t.d.eval(); if (t.d.mac_valid && t.d.mac_last && (!t.stalled || t.ticks % 29 < 19)) break; t.tick(); }
    t.byte(base.payload.back(), true); t.drain();
    return count;
}
int main(int argc, char** argv) {
    try {
        require(argc == 3, "usage: net_tx_tb TRACE STALLED");
        const auto cases = load(argv[1]);
        Driver test(std::stoi(argv[2]) != 0);
        const auto count = scenarios(test, cases);
        require(test.simultaneous > 0, "simultaneous drain/enqueue not exercised");
        std::cout << "PASS net_tx slots=" << TEST_SLOTS << " stalls=" << test.stalled << " cases=" << cases.size()
          << " scenarios=" << cases.size() + count << " frames=" << test.frames << " bytes=" << test.bytes << " input_events=" << test.inputs
          << " diagnostics=" << test.diagnostics << " config_errors=" << test.cfg_errors << " backpressure_cycles=" << test.full_cycles
          << " simultaneous=" << test.simultaneous << " cycles=" << test.ticks << '\n';
        return 0;
    } catch (const std::exception& e) { std::cerr << "FAIL " << e.what() << '\n'; return 1; }
}
