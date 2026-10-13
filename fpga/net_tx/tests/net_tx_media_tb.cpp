#include "Vtunnel_net_tx_media_test.h"
#include "verilated.h"
#include <algorithm>
#include <cstdint>
#include <fstream>
#include <iostream>
#include <sstream>
#include <stdexcept>
#include <string>
#include <tuple>
#include <vector>

#ifndef TEST_CHANNELS
#error TEST_CHANNELS required
#endif
using Bytes = std::vector<uint8_t>;
static void require(bool ok, const std::string& message) { if (!ok) throw std::runtime_error(message); }
static Bytes unhex(const std::string& s) {
    Bytes result;
    for (size_t i = 0; i < s.size(); i += 2) result.push_back(static_cast<uint8_t>(std::stoul(s.substr(i, 2), nullptr, 16)));
    return result;
}
struct Packet { uint32_t id; uint64_t time; Bytes payload, frame; std::vector<int32_t> samples; };
static std::vector<Packet> load(const std::string& path) {
    std::ifstream file(path); require(file.good(), "open composition fixture");
    std::vector<Packet> result;
    std::string line;
    while (std::getline(file, line)) {
        unsigned channels = 0; Packet p{}; std::string payload, frame, samples;
        std::istringstream s(line); s >> channels >> p.id >> p.time >> payload >> frame >> samples;
        require(!s.fail(), "parse composition fixture");
        if (channels != TEST_CHANNELS) continue;
        p.payload = unhex(payload); p.frame = unhex(frame);
        std::istringstream words(samples); std::string word;
        while (std::getline(words, word, ',')) p.samples.push_back(std::stoi(word));
        require(p.samples.size() == 3 * TEST_CHANNELS, "sample shape"); result.push_back(p);
    }
    require(result.size() == 32, "composition packet count"); return result;
}
using FrameHeld = std::tuple<unsigned, unsigned, unsigned, uint32_t, uint32_t, unsigned, uint32_t, uint32_t, uint32_t>;
using PayloadHeld = std::tuple<unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, uint32_t, uint32_t, uint32_t, uint32_t>;
int main(int argc, char** argv) {
    try {
        require(argc == 4, "usage: composition FIXTURE STALLED PACED");
        const bool stalls = std::stoi(argv[2]) != 0, paced = std::stoi(argv[3]) != 0;
        const auto packets = load(argv[1]);
        Vtunnel_net_tx_media_test d;
        uint64_t cycles = 0, frame_bytes = 0, payload_bytes = 0, source_stalls = 0, maximum_lateness = 0;
        size_t frame_packet = 0, frame_offset = 0, payload_packet = 0, payload_offset = 0;
        bool frame_held = false, payload_held = false;
        FrameHeld old_frame{}; PayloadHeld old_payload{};
        auto frame_snapshot = [&]() -> FrameHeld { return {d.mac_data, d.mac_last, d.mac_frame_length, d.mac_packet_id, d.mac_epoch,
            d.mac_path, d.mac_time_ns[0], d.mac_time_ns[1], d.mac_time_ns[2]}; };
        auto payload_snapshot = [&]() -> PayloadHeld { return {d.rx_data, d.rx_last, d.rx_empty, d.rx_path, d.rx_frame_ok, d.rx_dscp,
            d.rx_packet_id, d.rx_arrival_ns[0], d.rx_arrival_ns[1], d.rx_arrival_ns[2]}; };
        auto tick = [&]() {
            d.clk = 0;
            d.frame_ready = !stalls || cycles % 64 < 59;
            d.payload_ready = !stalls || cycles % 61 < 56;
            d.eval();
            if (!d.rst) {
                if (frame_held) require(d.mac_valid && old_frame == frame_snapshot(), "composition held frame mismatch");
                if (payload_held) require(d.rx_valid && old_payload == payload_snapshot(), "composition held payload mismatch");
                if (d.mac_valid) {
                    require(frame_packet < packets.size(), "unexpected composition frame");
                    const auto& p = packets.at(frame_packet);
                    require(d.mac_data == p.frame.at(frame_offset), "composition frame byte mismatch offset=" + std::to_string(frame_offset));
                    require(d.mac_last == (frame_offset + 1 == p.frame.size()), "composition frame last mismatch");
                    require(d.mac_frame_length == p.frame.size() && d.mac_packet_id == p.id && d.mac_epoch == 7 && !d.mac_path &&
                        d.mac_time_ns[0] == 1000000000 && d.mac_time_ns[1] == 0 && d.mac_time_ns[2] == 256, "composition frame metadata mismatch");
                    if (d.mac_ready_actual) { ++frame_bytes; if (++frame_offset == p.frame.size()) { ++frame_packet; frame_offset = 0; } }
                }
                if (d.rx_valid) {
                    require(payload_packet < packets.size(), "unexpected roundtrip payload");
                    const auto& p = packets.at(payload_packet);
                    require(d.rx_data == p.payload.at(payload_offset), "roundtrip payload byte mismatch");
                    require(d.rx_last == (payload_offset + 1 == p.payload.size()) && !d.rx_empty, "roundtrip last/empty mismatch");
                    require(d.rx_packet_id == p.id && !d.rx_path && d.rx_frame_ok && d.rx_dscp == 34 &&
                        d.rx_arrival_ns[0] == 1000000000 && d.rx_arrival_ns[1] == 0 && d.rx_arrival_ns[2] == 256, "roundtrip metadata mismatch");
                    if (d.payload_ready) { ++payload_bytes; if (++payload_offset == p.payload.size()) { ++payload_packet; payload_offset = 0; } }
                }
                frame_held = d.mac_valid && !d.mac_ready_actual; old_frame = frame_snapshot();
                payload_held = d.rx_valid && !d.payload_ready; old_payload = payload_snapshot();
            }
            const bool source_taken = d.source_valid && d.source_ready;
            if (d.source_valid && !d.source_ready && !d.rst) ++source_stalls;
            d.clk = 1; d.eval(); ++cycles;
            require(!d.configuration_error && d.media_tx_errors == 0 && d.tx_rejected == 0 && d.rx_rejected == 0 && d.rx_overflow == 0, "composition diagnostic failure");
            return source_taken;
        };
        d.now_ns[0] = 1000000000; d.now_ns[1] = 0; d.now_ns[2] = 256;
        d.rst = 1; tick(); d.rst = 0; d.cfg_valid = 1; tick(); d.cfg_valid = 0;
        const uint64_t origin = cycles;
        for (size_t packet = 0; packet < packets.size(); ++packet) {
            const auto& p = packets[packet];
            for (size_t word = 0; word < p.samples.size(); ++word) {
                const uint64_t sample = packet * 3 + word / TEST_CHANNELS;
                const uint64_t due = origin + sample * 50000000 / 96000 + word % TEST_CHANNELS;
                if (paced) while (cycles < due) tick();
                d.source_valid = 1; d.source_data = static_cast<uint32_t>(p.samples[word]) & 0xffffff;
                d.source_channel = word % TEST_CHANNELS; d.source_time = p.time + word / TEST_CHANNELS;
                d.source_last = word % TEST_CHANNELS == TEST_CHANNELS - 1;
                unsigned timeout = 0;
                while (!tick()) require(++timeout < 500000, "source timeout");
                if (paced) maximum_lateness = std::max(maximum_lateness, cycles - 1 - due);
                d.source_valid = 0;
            }
        }
        for (unsigned timeout = 0; payload_packet < packets.size(); ++timeout) { require(timeout < 500000, "composition drain timeout"); tick(); }
        require(frame_packet == packets.size() && d.tx_accepted == packets.size() && d.tx_sent == packets.size() && d.rx_accepted == packets.size(), "composition final packet counts");
        if (paced) require(source_stalls == 0 && maximum_lateness == 0, "paced source missed schedule");
        std::cout << "PASS composition channels=" << TEST_CHANNELS << " stalls=" << stalls << " paced=" << paced << " frames=" << frame_packet
            << " frame_bytes=" << frame_bytes << " payload_bytes=" << payload_bytes << " samples=" << 32 * 3 * TEST_CHANNELS
            << " source_backpressure_cycles=" << source_stalls << " maximum_lateness_cycles=" << maximum_lateness << " cycles=" << cycles << '\n';
        return 0;
    } catch (const std::exception& e) { std::cerr << "FAIL " << e.what() << '\n'; return 1; }
}
