#ifdef NET_INTEGRATION
#include "Vtunnel_net_media_test.h"
using Model = Vtunnel_net_media_test;
#else
#include "Vtunnel_net_rx.h"
using Model = Vtunnel_net_rx;
#endif
#include "verilated.h"
#include <algorithm>
#include <array>
#include <cstdint>
#include <deque>
#include <fstream>
#include <iostream>
#include <optional>
#include <sstream>
#include <stdexcept>
#include <string>
#include <tuple>
#include <vector>

struct Case {
    std::string name;
    std::uint32_t id{};
    unsigned flags{}, vid{}, port{}, fcs{}, path{}, reason{}, disposition{}, mismatch{}, dscp{};
    std::uint64_t arrival{};
    std::uint32_t arrival_high{};
    std::vector<std::uint8_t> frame, payload;
};

static std::vector<std::uint8_t> unhex(const std::string& value) {
    if (value == "-") return {};
    if (value.size() % 2 != 0) throw std::runtime_error("odd hex");
    std::vector<std::uint8_t> bytes;
    for (std::size_t i = 0; i < value.size(); i += 2)
        bytes.push_back(static_cast<std::uint8_t>(std::stoul(value.substr(i, 2), nullptr, 16)));
    return bytes;
}

static std::vector<Case> read_cases(const char* path) {
    std::ifstream file(path);
    if (!file) throw std::runtime_error("cannot open trace");
    std::vector<Case> cases;
    std::string line;
    while (std::getline(file, line)) {
        std::istringstream in(line);
        std::string command, frame, payload, extra;
        Case c;
        std::size_t payload_length{};
        if (!(in >> command >> c.name >> c.id >> c.flags >> c.vid >> c.port >> c.fcs >> c.path
            >> c.arrival >> c.reason >> c.disposition >> c.mismatch >> c.dscp >> frame >> payload >> payload_length >> c.arrival_high)
            || command != "CASE" || (in >> extra)) throw std::runtime_error("bad fixture: " + line);
        c.frame = unhex(frame); c.payload = unhex(payload);
        if (c.payload.size() != payload_length || c.frame.empty()) throw std::runtime_error("bad fixture length");
        cases.push_back(c);
    }
    if (cases.empty()) throw std::runtime_error("empty fixtures");
    return cases;
}

class Driver {
public:
    Model dut;
    std::uint64_t cycles{}, bytes{}, packets{}, rejects{}, stalls{}, scenarios{}, stream_frames{};
    bool stall_mode{};
    int force_ready = -1;
    std::string context;
    struct Pending { Case c; std::size_t offset{}; bool completed{}; };
    std::deque<Pending> pending;
    std::vector<std::pair<std::uint32_t, unsigned>> diagnostics;
    using Held = std::tuple<unsigned, unsigned, unsigned, unsigned, unsigned, std::array<std::uint32_t, 3>, std::uint32_t, unsigned>;
    std::optional<Held> held;

    [[noreturn]] void fail(const std::string& reason) const {
        throw std::runtime_error(context + " cycle=" + std::to_string(cycles) + " " + reason);
    }
    void check(bool condition, const std::string& reason) const { if (!condition) fail(reason); }
    Held outputs() const {
        return {dut.rx_valid, dut.rx_data, dut.rx_last, dut.rx_empty, dut.rx_frame_ok,
            {dut.rx_arrival_ns[0], dut.rx_arrival_ns[1], dut.rx_arrival_ns[2]},
            dut.rx_packet_id, (unsigned(dut.rx_path) << 8) | dut.rx_dscp};
    }
    bool actual_ready() const {
#ifdef NET_INTEGRATION
        return dut.rx_ready_actual;
#else
        return dut.rx_ready;
#endif
    }
    void tick() {
        dut.clk = 0;
        dut.rx_ready = force_ready < 0 ? (!stall_mode || cycles % 11 >= 4) : force_ready != 0;
        dut.eval();
        if (!dut.rst) {
            if (held) check(outputs() == *held, "stalled payload/metadata changed");
            if (dut.rx_valid) {
                check(!pending.empty(), "unexpected publication");
                auto& p = pending.front();
                check(p.completed, "partial frame published before FCS/end verdict");
                check(dut.rx_packet_id == p.c.id && dut.rx_path == p.c.path &&
                    dut.rx_arrival_ns[0] == std::uint32_t(p.c.arrival) && dut.rx_arrival_ns[1] == std::uint32_t(p.c.arrival >> 32) &&
                    dut.rx_arrival_ns[2] == p.c.arrival_high && dut.rx_dscp == p.c.dscp && dut.rx_frame_ok,
                    "output metadata mismatch id=" + std::to_string(dut.rx_packet_id) + "/" + std::to_string(p.c.id) +
                    " path=" + std::to_string(dut.rx_path) + "/" + std::to_string(p.c.path) +
                    " arrival_high=" + std::to_string(dut.rx_arrival_ns[2]) + "/" + std::to_string(p.c.arrival_high) +
                    " dscp=" + std::to_string(dut.rx_dscp) + "/" + std::to_string(p.c.dscp) +
                    " good=" + std::to_string(dut.rx_frame_ok));
                check(bool(dut.rx_empty) == p.c.payload.empty(), "empty marker mismatch");
                check(bool(dut.rx_last) == (p.c.payload.empty() || p.offset + 1 == p.c.payload.size()), "last mismatch");
                if (!p.c.payload.empty()) check(dut.rx_data == p.c.payload[p.offset], "payload byte mismatch");
                if (actual_ready()) {
                    if (!p.c.payload.empty()) { ++bytes; ++p.offset; }
                    if (dut.rx_last) { ++packets; pending.pop_front(); }
                } else ++stalls;
            }
            held = dut.rx_valid && !actual_ready() ? std::optional<Held>(outputs()) : std::nullopt;
        } else held.reset();
        dut.clk = 1; dut.eval(); ++cycles;
        if (!dut.rst && dut.reject_valid) {
            diagnostics.emplace_back(dut.reject_packet_id, dut.reject_reason); ++rejects;
        }
    }
    void idle(unsigned count) { dut.mac_valid = 0; dut.mac_abort = 0; for (unsigned i = 0; i < count; ++i) tick(); }
    void reset() {
        dut.mac_valid = 0; dut.mac_abort = 0; dut.cfg_valid = 0; dut.rst = 1;
        tick(); tick(); dut.rst = 0; dut.clk = 0; dut.eval();
        check(!dut.rx_valid && !dut.accepted_count && !dut.rejected_count && !dut.overflow_count, "reset state");
        pending.clear(); diagnostics.clear(); held.reset();
    }
    void configure(const Case& c) {
        dut.cfg_local_mac = 0x020000000001ULL; dut.cfg_local_ip = 0xc0000201;
        dut.cfg_media_port = c.port; dut.cfg_unicast = c.flags & 1;
        dut.cfg_multicast = (c.flags >> 1) & 1; dut.cfg_group_ip = 0xef54002a;
        dut.cfg_untagged = (c.flags >> 2) & 1; dut.cfg_tagged = (c.flags >> 3) & 1;
        dut.cfg_vlan_id = c.vid; dut.cfg_valid = 1;
        dut.clk = 0; dut.eval(); check(dut.cfg_ready, "config unexpectedly blocked");
        tick(); check(!dut.cfg_error, "config rejected"); dut.cfg_valid = 0;
    }
    void send(const Case& c, bool expect_accept, std::size_t prefix = 0) {
        ++stream_frames;
        if (expect_accept) pending.push_back({c, 0, false});
        const auto count = prefix == 0 ? c.frame.size() : prefix;
        for (std::size_t i = 0; i < count; ++i) {
            if (stall_mode && i % 17 == 8) idle(2);
            dut.mac_valid = 1; dut.mac_data = c.frame[i];
            dut.mac_last = prefix == 0 && i + 1 == count;
            dut.mac_frame_ok = dut.mac_last ? c.fcs : (i % 3 == 0);
            dut.mac_packet_id = i == 0 ? c.id : c.id ^ 0xdeaddead;
            dut.mac_path = i == 0 ? c.path : !c.path;
            const auto arrival = i == 0 ? c.arrival : c.arrival + i * 731;
            dut.mac_arrival_ns[0] = std::uint32_t(arrival);
            dut.mac_arrival_ns[1] = std::uint32_t(arrival >> 32);
            dut.mac_arrival_ns[2] = i == 0 ? c.arrival_high : c.arrival_high ^ 0x5a5a;
            dut.clk = 0; dut.eval(); check(dut.mac_ready, "MAC backpressured");
            if (expect_accept && dut.mac_last) {
                auto p = std::find_if(pending.begin(), pending.end(), [&c](const auto& value) { return value.c.id == c.id; });
                check(p != pending.end(), "expected packet missing"); p->completed = true;
            }
            tick();
        }
        dut.mac_valid = 0;
    }
    void drain() {
        const auto deadline = cycles + 100000;
        while (!pending.empty() && cycles < deadline) idle(1);
        check(pending.empty(), "output did not drain"); idle(4);
    }
    void media_result(const Case& c) {
#ifdef NET_INTEGRATION
        idle(5);
        const unsigned d = c.reason == 0 ? c.disposition : 255;
        check(dut.media_received == unsigned(d == 0) && dut.media_unknown == unsigned(d == 1) &&
            dut.media_generation == unsigned(d == 2) && dut.media_invalid == unsigned(d == 3) &&
            dut.media_late == unsigned(d == 4) && dut.media_duplicate == unsigned(d == 5) &&
            dut.media_path_mismatch == (c.reason == 0 ? c.mismatch : 0), "real Rust media disposition/counter mismatch");
#else
        (void)c;
#endif
    }
    void single(const Case& c) {
        context = c.name; ++scenarios; force_ready = -1; reset(); configure(c);
        send(c, c.reason == 0); drain();
        check(dut.accepted_count == unsigned(c.reason == 0) && dut.rejected_count == unsigned(c.reason != 0) &&
            dut.overflow_count == 0, "network counter mismatch");
        if (c.reason) check(diagnostics == std::vector<std::pair<std::uint32_t, unsigned>>{{c.id, c.reason}}, "reject identity/reason mismatch");
        else check(diagnostics.empty(), "accepted packet rejected");
        media_result(c);
    }
    void special(const std::vector<Case>& cases) {
        auto base = cases.front();
        // Every abort point, including the final payload byte, is unpublished.
        for (const auto prefix : {std::size_t(1), std::size_t(13), std::size_t(33), base.frame.size() - 1}) {
            context = "abort-" + std::to_string(prefix); ++scenarios; force_ready = 0; reset(); configure(base);
            send(base, false, prefix); dut.mac_abort = 1; tick(); dut.mac_abort = 0;
            check(diagnostics == std::vector<std::pair<std::uint32_t, unsigned>>{{base.id, 13}}, "abort diagnostic mismatch");
            check(dut.accepted_count == 0 && !dut.rx_valid, "aborted packet published");
            force_ready = -1; send(base, true); drain();
            check(dut.accepted_count == 1 && dut.rejected_count == 1, "abort recovery counters");
        }
        // Reset abandons an incomplete frame and flushes a held output/queue.
        context = "reset-mid-frame"; ++scenarios; force_ready = 0; reset(); configure(base);
        send(base, false, 35); reset(); configure(base); force_ready = -1; send(base, true); drain();
        check(dut.accepted_count == 1 && dut.rejected_count == 0, "input reset recovery");
        context = "reset-stalled-output"; ++scenarios; force_ready = 0; reset(); configure(base);
        send(base, true); idle(5); check(dut.rx_valid, "missing held output"); reset(); idle(10);
        configure(base); force_ready = -1; send(base, true); drain(); check(dut.accepted_count == 1, "output reset recovery");
        context = "reset-partial-output"; ++scenarios; force_ready = 1; reset(); configure(base);
        send(base, true); while (pending.front().offset < 5) idle(1); force_ready = 0; reset();
        configure(base); force_ready = -1; send(base, true); drain(); check(dut.accepted_count == 1, "partial output reset recovery");
        // The queue includes the stalled output. Overflow decision is at SOF.
        context = "queue-overflow"; ++scenarios; force_ready = 0; reset(); configure(base);
        for (unsigned i = 0; i < TEST_SLOTS + 3; ++i) {
            auto c = base; c.id = 10000 + i; c.arrival += i; c.path = i % 2;
            send(c, i < TEST_SLOTS);
        }
        check(dut.accepted_count == TEST_SLOTS && dut.rejected_count == 3 && dut.overflow_count == 3, "overflow counters");
        for (unsigned i = 0; i < 3; ++i) check(diagnostics[i] == std::pair<std::uint32_t, unsigned>{10000 + TEST_SLOTS + i, 12}, "overflow reason/identity");
        force_ready = -1; drain(); auto recovered = base; recovered.id = 20000; send(recovered, true); drain();
        check(dut.accepted_count == TEST_SLOTS + 1, "overflow recovery");
        // Source never pauses between frames; lengths alternate including MTU.
        context = "back-to-back"; ++scenarios; force_ready = 1; reset(); configure(base);
        const bool saved_stalls = stall_mode; stall_mode = false;
        unsigned sent = 0, dropped = 0;
        for (unsigned i = 0; i < 256; ++i) {
            const auto& selected = cases[i % 2 == 0 ? 4 : 62];
            check(selected.reason == 0, "throughput fixture is rejected");
            auto c = selected; c.id = 30000 + i; c.path = i % 2;
            const bool room = pending.size() < TEST_SLOTS;
            send(c, room); if (room) ++sent; else ++dropped;
        }
        drain(); check(dut.accepted_count == sent && dut.rejected_count == dropped && dut.overflow_count == dropped, "throughput counter mismatch");
        if (TEST_SLOTS >= 3) check(dropped == 0, "mixed-length line-rate overflow");
        // Two banks sustain either minimum frames or MTU frames with no gaps.
        reset(); configure(base);
        for (unsigned i = 0; i < 512; ++i) {
            auto c = cases[i < 256 ? 4 : 62]; c.id = 50000 + i;
            send(c, true);
        }
        drain(); check(dut.accepted_count == 512 && dut.rejected_count == 0, "min/MTU line-rate overflow");
        stall_mode = saved_stalls;
        // A rejected middle frame cannot contaminate either neighboring frame.
        context = "reject-between-accepted"; ++scenarios; force_ready = -1; reset(); configure(base);
        auto next = base; next.id = 40001; auto bad = base; bad.id = 40002; bad.fcs = 0;
        auto last = base; last.id = 40003; send(next, true); send(bad, false); send(last, true); drain();
        check(dut.accepted_count == 2 && dut.rejected_count == 1, "reject isolation counters");
        // Config cannot change mid-frame; queued packet metadata remains held.
        context = "configuration-contract"; ++scenarios; force_ready = 0; reset(); configure(base);
        send(base, true); idle(3); dut.cfg_valid = 1; dut.cfg_media_port = 6000;
        dut.clk = 0; dut.eval(); check(dut.cfg_ready, "idle config not ready"); tick(); dut.cfg_valid = 0;
        force_ready = -1; drain(); send(base, false); idle(5);
        check(dut.accepted_count == 1 && dut.rejected_count == 1 && diagnostics.back().second == 9, "endpoint config not applied");
        reset(); configure(base); send(base, false, 20);
        dut.cfg_valid = 1; dut.cfg_media_port = 6000; dut.clk = 0; dut.eval(); check(!dut.cfg_ready, "mid-frame config accepted");
        tick(); dut.cfg_valid = 0; dut.mac_abort = 1; tick(); dut.mac_abort = 0;
        send(base, true); drain(); check(dut.accepted_count == 1, "blocked config changed policy");
        // Invalid config reports an error and preserves the accepted endpoint.
        context = "invalid-config"; ++scenarios; reset(); configure(base);
        for (unsigned field = 0; field < 7; ++field) {
            dut.cfg_valid = 1; dut.cfg_media_port = base.port; dut.cfg_vlan_id = 84;
            dut.cfg_local_mac = 0x020000000001ULL; dut.cfg_local_ip = 0xc0000201; dut.cfg_group_ip = 0xef54002a;
            dut.cfg_untagged = 1; dut.cfg_tagged = 1;
            switch (field) {
                case 0: dut.cfg_media_port = 0; break;
                case 1: dut.cfg_vlan_id = 4095; break;
                case 2: dut.cfg_local_mac = 0x010000000001ULL; break;
                case 3: dut.cfg_local_ip = 0; break;
                case 4: dut.cfg_local_ip = 0xef54002a; break;
                case 5: dut.cfg_group_ip = 0xe0000181; break;
                default: dut.cfg_untagged = 0; dut.cfg_tagged = 0; break;
            }
            tick(); check(dut.cfg_error, "invalid config accepted"); dut.cfg_valid = 0;
        }
        send(base, true); drain(); check(dut.accepted_count == 1 && dut.rejected_count == 0, "invalid config replaced policy");
        context = "unconfigured-frame"; ++scenarios; reset(); send(base, false); idle(5);
        check(dut.rejected_count == 1 && diagnostics.back().second == 14, "unconfigured frame admitted");
    }
};

int main(int argc, char** argv) {
    try {
        if (argc != 3) throw std::runtime_error("usage: model TRACE STALLS");
        Verilated::commandArgs(argc, argv);
        auto cases = read_cases(argv[1]); Driver driver; driver.stall_mode = std::string(argv[2]) == "1";
        std::uint64_t fixture_bytes = 0, fixture_packets = 0, fixture_rejects = 0, fixture_empty = 0;
        for (const auto& c : cases) {
            driver.single(c);
            if (c.reason == 0) {
                ++fixture_packets; fixture_bytes += c.payload.size(); fixture_empty += c.payload.empty();
            } else ++fixture_rejects;
        }
        driver.check(driver.bytes == fixture_bytes && driver.packets == fixture_packets && driver.rejects == fixture_rejects,
            "incomplete fixture comparison");
        driver.special(cases);
        std::cout << "PASS net cases=" << cases.size() << " scenarios=" << driver.scenarios
            << " frames=" << driver.stream_frames << " packets=" << driver.packets << " bytes=" << driver.bytes
            << " diagnostics=" << driver.rejects << " stalled_cycles=" << driver.stalls << " cycles=" << driver.cycles
            << " fixture_bytes=" << fixture_bytes << " fixture_packets=" << fixture_packets
            << " fixture_rejects=" << fixture_rejects << " fixture_empty=" << fixture_empty
#ifdef NET_INTEGRATION
            << " integration=1"
#else
            << " integration=0"
#endif
            << " slots=" << TEST_SLOTS << '\n';
    } catch (const std::exception& error) { std::cerr << "FAIL " << error.what() << '\n'; return 1; }
}
