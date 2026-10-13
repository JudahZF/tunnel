// Port-level differential driver. Expected media bytes, samples and receiver
// counters come exclusively from tunnel-fpga-oracle's real Rust media APIs.
#include "Vtunnel_media_engine.h"
#include "verilated.h"
#if VM_TRACE
#include "verilated_vcd_c.h"
#endif

#include <array>
#include <cstdint>
#include <deque>
#include <fstream>
#include <iostream>
#include <optional>
#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

using Nanoseconds = unsigned __int128;

static Nanoseconds parse_nanoseconds(const std::string &text) {
    if (text.empty()) throw std::runtime_error("empty nanosecond field");
    constexpr Nanoseconds maximum = (Nanoseconds{1} << 80) - 1;
    Nanoseconds value = 0;
    for (const char character : text) {
        if (character < '0' || character > '9') throw std::runtime_error("invalid decimal nanosecond field");
        const unsigned digit = static_cast<unsigned>(character - '0');
        if (value > (maximum - digit) / 10) throw std::runtime_error("nanosecond field exceeds 80 bits");
        value = value * 10 + digit;
    }
    return value;
}

static void set_nanoseconds(VlWide<3> &port, Nanoseconds value) {
    port[0] = static_cast<uint32_t>(value);
    port[1] = static_cast<uint32_t>(value >> 32);
    port[2] = static_cast<uint32_t>(value >> 64) & 0xffffU;
}

struct Capture {
    int32_t data;
    uint16_t channel;
    uint64_t time;
    bool last;
    bool missing;
    bool operator==(const Capture &other) const {
        return data == other.data && channel == other.channel && time == other.time &&
               last == other.last && missing == other.missing;
    }
};

struct Byte {
    uint8_t data;
    bool last;
    bool operator==(const Byte &other) const { return data == other.data && last == other.last; }
};

static std::string describe(const Capture &sample) {
    std::ostringstream text;
    text << "value=" << sample.data << " channel=" << sample.channel << " time=" << sample.time
         << " last=" << sample.last << " missing=" << sample.missing;
    return text.str();
}

static std::vector<uint8_t> unhex(const std::string &hex) {
    if (hex.empty() || hex.size() % 2 != 0) throw std::runtime_error("invalid fixture hex length");
    std::vector<uint8_t> output;
    for (size_t at = 0; at < hex.size(); at += 2) {
        const std::string word = hex.substr(at, 2);
        size_t used = 0;
        const auto byte = std::stoul(word, &used, 16);
        if (used != 2 || byte > 255) throw std::runtime_error("invalid fixture hex byte");
        output.push_back(static_cast<uint8_t>(byte));
    }
    return output;
}

class Driver {
    static constexpr uint64_t limit = 20000;
    Vtunnel_media_engine dut;
    std::ifstream fixture;
    const bool stalls;
    uint16_t channels = 0;
    size_t line = 0;
    std::string scenario = "format";
    std::deque<Capture> captures;
    std::deque<Byte> bytes;
    std::optional<Capture> held_capture;
    std::optional<Byte> held_byte;
    bool saw_config_error = false;
    bool hold_tx = false, hold_capture = false;
    uint64_t paced_clock_hz = 0, paced_started = 0;
    Nanoseconds paced_base_ns = 0;
#if VM_TRACE
    VerilatedVcdC waveform;
    bool wave_open = false, wave_active = false;
    std::string wave_scenario;
    uint64_t wave_limit = 0, wave_cycles = 0;
#endif

    struct Handshakes { bool config, rx, present, source; };

    [[noreturn]] void fail(const std::string &message) const {
        throw std::runtime_error(scenario + ": fixture line " + std::to_string(line) +
                                 ", cycle " + std::to_string(cycles) + ": " + message);
    }

    Capture capture() const {
        const auto bits = static_cast<uint32_t>(dut.sample_data) & 0xffffffU;
        const auto value = static_cast<int32_t>(bits ^ 0x800000U) - 0x800000;
        return {value, static_cast<uint16_t>(dut.sample_channel), dut.sample_time,
                bool(dut.sample_last), bool(dut.sample_missing)};
    }

    std::array<uint32_t, 9> status() const {
        return {dut.received_count, dut.duplicate_count, dut.late_count, dut.lost_count,
                dut.invalid_count, dut.unknown_flow_count, dut.wrong_generation_count,
                dut.path_mismatch_count, dut.tx_error_count};
    }

    Handshakes tick() {
        if (paced_clock_hz) {
            set_nanoseconds(dut.now_ns, paced_base_ns + Nanoseconds{cycles - paced_started} * 1000000000 / paced_clock_hz);
        }
        dut.clk = 0;
        dut.sample_ready = !hold_capture && (!stalls || cycles % 11 >= 4);
        dut.tx_ready = !hold_tx && (!stalls || cycles % 13 >= 5);
        dut.eval();
#if VM_TRACE
        if (wave_active && wave_cycles < wave_limit) waveform.dump(cycles * 2);
#endif
        if (!dut.rst) {
            if (dut.tx_sample_valid && !dut.tx_sample_ready) ++source_backpressure_cycles;
            if (!dut.time_valid && dut.tx_valid) fail("TX media asserted while time is invalid");
            if (held_capture && (!dut.sample_valid || !(capture() == *held_capture)))
                fail("capture changed or valid dropped during output stall");
            const Byte byte{static_cast<uint8_t>(dut.tx_data), bool(dut.tx_last)};
            if (held_byte && (!dut.tx_valid || !(byte == *held_byte)))
                fail("TX byte/last changed or valid dropped during output stall");
            if (dut.sample_valid) {
                const Capture actual = capture();
                if (captures.empty()) fail("unexpected capture: " + describe(actual));
                if (!(actual == captures.front()))
                    fail("capture expected " + describe(captures.front()) + "; actual " + describe(actual));
                if (dut.sample_ready) { captures.pop_front(); ++capture_samples; }
                held_capture = dut.sample_ready ? std::nullopt : std::optional<Capture>(actual);
                if (!dut.sample_ready) ++capture_stall_cycles;
            } else { held_capture.reset(); }
            if (dut.tx_valid) {
                if (bytes.empty()) fail("unexpected TX byte");
                if (!(byte == bytes.front())) {
                    std::ostringstream message;
                    message << "TX expected byte=" << unsigned(bytes.front().data)
                            << " last=" << bytes.front().last << "; actual byte="
                            << unsigned(byte.data) << " last=" << byte.last;
                    fail(message.str());
                }
                if (dut.tx_ready) {
                    if (byte.last) ++tx_packets;
                    bytes.pop_front(); ++tx_bytes;
                }
                held_byte = dut.tx_ready ? std::nullopt : std::optional<Byte>(byte);
                if (!dut.tx_ready) ++tx_stall_cycles;
            } else { held_byte.reset(); }
        }
        const Handshakes transfers{bool(dut.cfg_valid && dut.cfg_ready),
                                  bool(dut.rx_valid && dut.rx_ready),
                                  bool(dut.present_valid && dut.present_ready),
                                  bool(dut.tx_sample_valid && dut.tx_sample_ready)};
        dut.clk = 1;
        dut.eval();
#if VM_TRACE
        if (wave_active && wave_cycles < wave_limit) {
            waveform.dump(cycles * 2 + 1);
            ++wave_cycles;
        }
#endif
        if (!dut.rst && dut.cfg_error) saw_config_error = true;
        ++cycles;
        if (cycles > 20000000) fail("total simulation cycle budget exceeded");
        return transfers;
    }

    void idle(uint64_t count) { for (uint64_t i = 0; i < count; ++i) tick(); }

    void drain(bool include_tx = true) {
        for (uint64_t i = 0; i < limit; ++i) {
            if (captures.empty() && (!include_tx || bytes.empty())) { idle(8); return; }
            tick();
        }
        fail("output drain timeout: " + std::to_string(captures.size()) + " samples, " +
             std::to_string(bytes.size()) + " bytes still expected");
    }

    std::istringstream next() {
        std::string text;
        while (std::getline(fixture, text)) {
            ++line;
            if (!text.empty() && text[0] != '#') return std::istringstream(text);
        }
        return std::istringstream();
    }

    template<typename T> T field(std::istringstream &input) {
        T value{};
        if (!(input >> value)) fail("missing or malformed fixture field");
        return value;
    }

    void config(std::istringstream &input) {
        dut.cfg_flow_id = field<uint32_t>(input);
        dut.cfg_generation = field<uint16_t>(input);
        dut.cfg_activate = field<uint64_t>(input);
        const bool rejected = field<bool>(input);
        saw_config_error = false;
        dut.cfg_valid = 1;
        bool accepted = false;
        for (uint64_t i = 0; i < limit; ++i) {
            if (tick().config) { accepted = true; break; }
        }
        dut.cfg_valid = 0;
        if (!accepted) fail("configuration handshake timeout");
        idle(8);
        if (saw_config_error != rejected) fail("configuration rejection differs from interface contract");
        ++configs;
    }

    void receive(std::istringstream &input, bool complete = true, bool empty = false) {
        dut.rx_path = field<bool>(input);
        dut.rx_frame_ok = field<bool>(input);
        set_nanoseconds(dut.rx_arrival_ns, parse_nanoseconds(field<std::string>(input)));
        const auto datagram = empty ? std::vector<uint8_t>{0xa5} : unhex(field<std::string>(input));
        dut.rx_empty = empty;
        for (size_t at = 0; at < datagram.size(); ++at) {
            if (stalls && at % 5 == 0) { dut.rx_valid = 0; idle(2); ++input_bubbles; }
            dut.rx_valid = 1;
            dut.rx_data = datagram[at];
            dut.rx_last = complete && at + 1 == datagram.size();
            bool accepted = false;
            for (uint64_t i = 0; i < limit; ++i) {
                if (tick().rx) { accepted = true; if (!empty) ++rx_bytes; break; }
                if (!dut.time_valid && i == 31) break;
            }
            if (!accepted) {
                if (!dut.time_valid) break; // A lock gate may decline inputs until reset.
                fail("RX byte handshake timeout at byte " + std::to_string(at));
            }
        }
        dut.rx_valid = 0;
        dut.rx_last = 0;
        dut.rx_empty = 0;
        if (empty) ++rx_empty_packets;
        if (complete) ++rx_packets;
        // Validation and atomic publication can use multiple internal cycles.
        idle(8);
    }

    void present(std::istringstream &input) {
        const auto time = field<uint64_t>(input);
        const auto count = field<uint16_t>(input);
        if (count != channels) fail("capture fixture channel count differs from build");
        for (uint16_t channel = 0; channel < count; ++channel) {
            auto item = next();
            if (field<std::string>(item) != "SAMPLE") fail("expected SAMPLE fixture record");
            const Capture expected{field<int32_t>(item), field<uint16_t>(item), field<uint64_t>(item),
                                   field<bool>(item), field<bool>(item)};
            if (expected.channel != channel || expected.time != time) fail("unordered capture fixture");
            captures.push_back(expected);
        }
        dut.present_time = time;
        dut.present_valid = 1;
        bool accepted = false;
        for (uint64_t i = 0; i < limit; ++i) {
            if (tick().present) { accepted = true; break; }
        }
        dut.present_valid = 0;
        if (!accepted) fail("presentation handshake timeout");
        if (hold_capture) idle(8);
        else drain(false);
    }

    void transmit(std::istringstream &input, bool paced = false) {
        const auto time = field<uint64_t>(input);
        const auto frames = field<uint32_t>(input);
        const auto packets = field<uint32_t>(input);
        const auto clock_hz = paced ? field<uint64_t>(input) : 0;
        const auto start_ns = paced ? parse_nanoseconds(field<std::string>(input)) : 0;
        if (paced && clock_hz == 0) fail("zero paced source clock");
        for (uint32_t packet = 0; packet < packets; ++packet) {
            auto item = next();
            if (field<std::string>(item) != "DATAGRAM") fail("expected DATAGRAM fixture record");
            const auto datagram = unhex(field<std::string>(item));
            for (size_t at = 0; at < datagram.size(); ++at)
                bytes.push_back({datagram[at], at + 1 == datagram.size()});
        }
        std::vector<int32_t> source;
        for (uint64_t sample = 0; sample < uint64_t(frames) * channels; ++sample) {
            auto item = next();
            if (field<std::string>(item) != "SOURCE") fail("expected SOURCE fixture record");
            source.push_back(field<int32_t>(item));
        }
        const auto backpressure_before = source_backpressure_cycles;
        paced_clock_hz = clock_hz; paced_started = cycles; paced_base_ns = start_ns;
        for (size_t at = 0; at < source.size(); ++at) {
            if (paced && at % channels == 0) {
                const auto frame = at / channels;
                const auto due = (uint64_t(frame) * clock_hz + TEST_RATE_HZ - 1) / TEST_RATE_HZ;
                dut.tx_sample_valid = 0;
                while (cycles - paced_started < due) tick();
            }
            if (stalls && at % 7 == 0) { dut.tx_sample_valid = 0; idle(3); ++input_bubbles; }
            dut.tx_sample_valid = 1;
            dut.tx_sample_data = static_cast<uint32_t>(source[at]) & 0xffffffU;
            dut.tx_sample_channel = at % channels;
            dut.tx_sample_time = time + at / channels;
            dut.tx_sample_last = at % channels + 1 == channels;
            bool accepted = false;
            for (uint64_t i = 0; i < limit; ++i) {
                if (tick().source) { accepted = true; ++source_samples; break; }
                if (!dut.time_valid && i == 31) break;
            }
            if (!accepted) {
                if (!dut.time_valid) break;
                fail("TX source handshake timeout at sample " + std::to_string(at));
            }
            if (paced && at % channels + 1 == channels) {
                ++paced_source_frames;
                const auto next_frame = at / channels + 1;
                const auto deadline = (uint64_t(next_frame) * clock_hz + TEST_RATE_HZ - 1) / TEST_RATE_HZ;
                if (cycles - paced_started > deadline) {
                    ++paced_late_frames;
                    if (!stalls) fail("paced frame missed its next 96k sample handoff at the compiled clock");
                }
            }
        }
        dut.tx_sample_valid = 0;
        if (hold_tx) idle(8);
        else drain();
        paced_clock_hz = 0;
        if (scenario == "tx-two-bank-fifo-order-and-full-backpressure" && source_backpressure_cycles == backpressure_before)
            fail("TX burst did not fill both packet banks and exercise source backpressure");
    }

    void check_status(std::istringstream &input) {
        std::array<uint32_t, 9> expected{};
        for (auto &counter : expected) counter = field<uint32_t>(input);
        for (uint64_t i = 0; i < limit; ++i) {
            tick();
            if (status() == expected) {
                idle(8);
                if (status() == expected) { ++status_snapshots; return; }
            }
        }
        const auto actual = status();
        constexpr std::array<const char *, 9> names{
            "received", "duplicate", "late", "lost", "invalid", "unknown_flow",
            "wrong_generation", "path_mismatch", "tx_error"};
        std::ostringstream message;
        message << "counter mismatch";
        for (size_t i = 0; i < actual.size(); ++i) {
            if (actual[i] != expected[i])
                message << " " << names[i] << " expected=" << expected[i] << " actual=" << actual[i];
        }
        fail(message.str());
    }

public:
    uint64_t cycles = 0, scenario_count = 0, configs = 0, rx_packets = 0, rx_bytes = 0;
    uint64_t capture_samples = 0, source_samples = 0, tx_packets = 0, tx_bytes = 0;
    uint64_t status_snapshots = 0, input_bubbles = 0, capture_stall_cycles = 0, tx_stall_cycles = 0;
    uint64_t discarded_tx_bytes = 0, discarded_tx_packets = 0;
    uint64_t step_discarded_tx_bytes = 0, step_discarded_tx_packets = 0, step_discarded_capture_samples = 0;
    uint64_t clock_steps = 0, rx_empty_packets = 0;
    uint64_t paced_source_frames = 0, paced_late_frames = 0, source_backpressure_cycles = 0;

    Driver(const std::string &path, bool enable_stalls, const std::string &wave_path, const std::string &wave_name, uint64_t wave_max) : fixture(path), stalls(enable_stalls) {
        if (!fixture) throw std::runtime_error("cannot open fixture " + path);
#if VM_TRACE
        if (!wave_path.empty()) {
            dut.trace(&waveform, 3);
            waveform.open(wave_path.c_str());
            if (!waveform.isOpen()) throw std::runtime_error("cannot open waveform " + wave_path);
            wave_open = true; wave_scenario = wave_name; wave_limit = wave_max;
        }
#else
        if (!wave_path.empty()) throw std::runtime_error("waveform requested from a build without --trace");
        (void)wave_name; (void)wave_max;
#endif
        dut.rst = 0; dut.time_valid = 1; set_nanoseconds(dut.now_ns, 0);
        dut.rx_empty = 0; dut.clock_step = 0;
        dut.cfg_valid = 0; dut.rx_valid = 0; dut.rx_last = 0;
        dut.present_valid = 0; dut.tx_sample_valid = 0;
    }

    void run() {
        bool have_format = false, ended = true;
        while (true) {
            auto input = next();
            std::string command;
            if (!(input >> command)) break;
            if (command == "FORMAT") {
                const auto version = field<unsigned>(input);
                if (have_format || (version != 1 && version != 2)) fail("unsupported fixture format");
                channels = field<uint16_t>(input);
                if (channels != TEST_CHANNELS || field<unsigned>(input) != TEST_PACKET_SAMPLES ||
                    field<unsigned>(input) != TEST_LATENCY_SAMPLES || field<unsigned>(input) != TEST_RATE_HZ)
                    fail("fixture does not match compiled engine parameters");
                if (version == 2 && (field<unsigned>(input) != TEST_RING_SLOTS ||
                    field<uint64_t>(input) != TEST_INTERNAL_DELAY_NS)) fail("fixture ring/delay differs from build");
                have_format = true;
            } else if (!have_format) { fail("fixture must begin with FORMAT"); }
            else if (command == "SCENARIO") {
                if (!ended) fail("previous scenario has no END");
                scenario = field<std::string>(input);
                ++scenario_count; ended = false;
#if VM_TRACE
                wave_active = wave_open && (wave_scenario.empty() || scenario == wave_scenario);
#endif
                std::cout << "  " << scenario << std::endl;
            } else if (command == "RESET") {
                if (hold_tx) {
                    discarded_tx_bytes += bytes.size();
                    for (const auto &byte : bytes) if (byte.last) ++discarded_tx_packets;
                    bytes.clear();
                }
                else drain();
                dut.cfg_valid = 0; dut.rx_valid = 0; dut.rx_empty = 0; dut.clock_step = 0; dut.present_valid = 0; dut.tx_sample_valid = 0;
                dut.time_valid = 1; set_nanoseconds(dut.now_ns, 0);
                held_capture.reset(); held_byte.reset();
                hold_tx = false;
                dut.rst = 1; idle(3); dut.rst = 0; idle(8);
                if (status() != std::array<uint32_t, 9>{}) fail("reset did not clear counters");
            } else if (command == "CLOCK_STEP") {
                if (hold_tx) {
                    step_discarded_tx_bytes += bytes.size();
                    for (const auto &byte : bytes) if (byte.last) ++step_discarded_tx_packets;
                    bytes.clear();
                } else drain();
                if (hold_capture) {
                    step_discarded_capture_samples += captures.size();
                    captures.clear(); hold_capture = false;
                }
                if (!captures.empty()) fail("clock step fixture has undrained capture expectations");
                dut.time_valid = field<bool>(input); set_nanoseconds(dut.now_ns, parse_nanoseconds(field<std::string>(input)));
                dut.cfg_valid = 0; dut.rx_valid = 0; dut.rx_last = 0; dut.rx_empty = 0;
                dut.present_valid = 0; dut.tx_sample_valid = 0;
                held_capture.reset(); held_byte.reset(); hold_tx = false;
                const auto before = status();
                dut.clock_step = 1;
                dut.clk = 0; dut.eval();
                if (dut.cfg_ready || dut.rx_ready || dut.present_ready || dut.tx_sample_ready || dut.sample_valid || dut.tx_valid)
                    fail("ready/valid transfer gate asserted during clock step");
                tick(); dut.clock_step = 0; idle(8);
                if (status() != before) fail("clock step changed cumulative counters");
                ++clock_steps;
            } else if (command == "TIME") {
                dut.time_valid = field<bool>(input); set_nanoseconds(dut.now_ns, parse_nanoseconds(field<std::string>(input)));
                if (!dut.time_valid) held_byte.reset();
                idle(8);
            } else if (command == "CONFIG") { config(input); }
            else if (command == "RX") { receive(input); }
            else if (command == "RX_EMPTY") { receive(input, true, true); }
            else if (command == "RX_PREFIX") { receive(input, false); }
            else if (command == "HOLD_TX") { hold_tx = true; }
            else if (command == "HOLD_CAPTURE") { hold_capture = true; }
            else if (command == "PRESENT") { present(input); }
            else if (command == "TX") { transmit(input); }
            else if (command == "TX_PACED") { transmit(input, true); }
            else if (command == "STATUS") { check_status(input); }
            else if (command == "END") { drain(); ended = true; }
            else { fail("unknown fixture command " + command); }
            std::string extra;
            if (input >> extra) fail("extra fixture fields after " + command);
        }
        if (!have_format || !ended || scenario_count == 0) fail("incomplete fixture");
        drain(); dut.final();
#if VM_TRACE
        if (wave_open) {
            waveform.close();
            if (!wave_cycles) fail("selected waveform scenario was not exercised");
        }
#endif
        if (stalls && (!input_bubbles || !capture_stall_cycles || !tx_stall_cycles))
            fail("stall run did not exercise all required source/output stalls");
        std::cout << "PASS C" << channels << (stalls ? " stalled" : " continuous")
                  << " scenarios=" << scenario_count << " configs=" << configs
                  << " rx_packets=" << rx_packets << " rx_bytes=" << rx_bytes
                  << " capture_samples=" << capture_samples << " source_samples=" << source_samples
                  << " tx_packets=" << tx_packets << " tx_bytes=" << tx_bytes
                  << " status_snapshots=" << status_snapshots << " cycles=" << cycles
                  << " input_bubbles=" << input_bubbles << " capture_stall_cycles=" << capture_stall_cycles
                  << " tx_stall_cycles=" << tx_stall_cycles
                  << " clock_steps=" << clock_steps << " rx_empty_packets=" << rx_empty_packets
                  << " paced_source_frames=" << paced_source_frames << " paced_late_frames=" << paced_late_frames
                  << " source_backpressure_cycles=" << source_backpressure_cycles << std::endl;
        std::cout << "reset_discarded_tx_bytes=" << discarded_tx_bytes
                  << " reset_discarded_tx_packets=" << discarded_tx_packets
                  << " step_discarded_tx_bytes=" << step_discarded_tx_bytes
                  << " step_discarded_tx_packets=" << step_discarded_tx_packets
                  << " step_discarded_capture_samples=" << step_discarded_capture_samples << std::endl;
#if VM_TRACE
        std::cout << "wave_cycles=" << wave_cycles << std::endl;
#endif
    }
};

int main(int argc, char **argv) {
    Verilated::commandArgs(argc, argv);
    if ((argc != 3 && argc != 6) || (std::string(argv[2]) != "0" && std::string(argv[2]) != "1")) {
        std::cerr << "usage: Vtunnel_media_engine TRACE_FILE STALLS=0|1 [VCD_FILE SCENARIO MAX_CYCLES]\n";
        return 2;
    }
    try {
        const std::string wave_path = argc == 6 ? argv[3] : "";
        const std::string wave_name = argc == 6 ? argv[4] : "";
        const auto wave_max = argc == 6 ? std::stoull(argv[5]) : 0;
        if (!wave_path.empty() && (wave_max == 0 || wave_max > 1000000)) throw std::runtime_error("waveform cycle bound must be 1..1000000");
#if VM_TRACE
        Verilated::traceEverOn(!wave_path.empty());
#endif
        Driver(argv[1], std::string(argv[2]) == "1", wave_path, wave_name, wave_max).run();
    }
    catch (const std::exception &error) { std::cerr << "FAIL " << error.what() << std::endl; return 1; }
    return 0;
}
