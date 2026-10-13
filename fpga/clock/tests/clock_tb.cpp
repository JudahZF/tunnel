#include "Vtunnel_disciplined_clock.h"
#include "verilated.h"

#include <array>
#include <cstdint>
#include <deque>
#include <fstream>
#include <functional>
#include <iostream>
#include <limits>
#include <stdexcept>
#include <string>

using U128 = unsigned __int128;
using I128 = __int128;
using Record = std::array<uint32_t, 12>;
constexpr uint64_t billion = 1000000000;
constexpr U128 max_ns = (U128{1} << 48) * billion - 1;
constexpr uint64_t max64 = std::numeric_limits<uint64_t>::max();
#ifndef TEST_REF_HZ
#define TEST_REF_HZ 125000000
#endif
#ifndef TEST_DEPTH
#define TEST_DEPTH 3
#endif

void require(bool condition, const std::string& reason) {
    if (!condition) throw std::runtime_error(reason);
}
uint64_t increment(int64_t frequency) {
    const U128 denominator = U128{TEST_REF_HZ} * 1000000000000ULL;
    const U128 numerator = (U128{billion} << 32) * static_cast<uint64_t>(1000000000000LL + frequency);
    return static_cast<uint64_t>((numerator + denominator / 2) / denominator);
}
template<size_t N> void wide(VlWide<N>& out, U128 value) {
    for (size_t i = 0; i < N; ++i) out[i] = static_cast<uint32_t>(value >> (32 * i));
}
template<size_t N> U128 wide_value(const VlWide<N>& value) {
    U128 result = 0;
    for (size_t i = 0; i < N; ++i) result |= U128{value[i]} << (32 * i);
    return result;
}
void append(Record& record, unsigned& position, U128 value, unsigned width) {
    for (unsigned bit = 0; bit < width; ++bit, ++position) {
        if (((value >> bit) & 1) != 0) record[position / 32] |= uint32_t{1} << (position % 32);
    }
}
Record copy_record(const VlWide<12>& data) {
    Record record{};
    for (size_t i = 0; i < record.size(); ++i) record[i] = data[i];
    return record;
}

struct Command {
    unsigned op = 7;
    uint64_t seconds = 0;
    uint32_t nanos = 0;
    I128 delta = 0;
    int64_t frequency = 0;
    uint32_t epoch = 1;
    bool rate96 = true;
    bool valid = true;
    unsigned state = 1;
    unsigned error = 0;
};
struct Model {
    U128 time = 0;
    uint64_t inc = increment(0);
    int64_t frequency = 0;
    bool initialized = false, valid = false, time_overflow = false, media_overflow = false, rate96 = false;
    unsigned state = 6;
    uint32_t epoch = 0;
    uint64_t timeline = 0, media = 0;
    U128 next_sample = 0;
    bool time_valid() const { return initialized && valid && !time_overflow; }
    bool media_valid() const { return time_valid() && !media_overflow; }
    uint64_t rate() const { return rate96 ? 96000 : 48000; }
    void initialize_media() {
        const U128 m = (time >> 32) * rate() / billion;
        media_overflow = m > max64;
        media = media_overflow ? 0 : static_cast<uint64_t>(m);
        next_sample = ((m + 1) * billion + rate() - 1) / rate();
    }
};

class Test {
public:
    Vtunnel_disciplined_clock dut;
    Model model;
    std::deque<Record> rx, tx;
    uint64_t cycles = 0, samples = 0, checked_records = 0, captures = 0, commands = 0, rejected = 0;
    uint64_t snapshots = 0, held_heads = 0, flushes = 0, simultaneous = 0;
    uint32_t rx_drops = 0, tx_drops = 0, rx_flushed = 0, tx_flushed = 0;

    Test() {
        dut.cmd_rsp_ready = 1;
        dut.snapshot_ready = 1;
        reset();
    }
    void reset() {
        dut.rst = 1;
        dut.cmd_valid = 0;
        dut.snapshot_req_valid = 0;
        dut.rx_event_valid = dut.tx_event_valid = 0;
        dut.rx_event_dropped = dut.tx_event_dropped = 0;
        dut.rx_timestamp_ready = dut.tx_timestamp_ready = 0;
        dut.clk = 0; dut.eval();
        dut.clk = 1; dut.eval();
        dut.rst = 0;
        model = Model{};
        rx.clear(); tx.clear();
        rx_drops = tx_drops = rx_flushed = tx_flushed = 0;
        dut.clk = 0; dut.eval();
    }
    Record event(bool transmit) const {
        Record r{};
        unsigned p = 0;
        append(r, p, static_cast<uint32_t>(model.time), 32);
        append(r, p, static_cast<uint32_t>((model.time >> 32) % billion), 32);
        append(r, p, (model.time >> 32) / billion, 48);
        append(r, p, model.time_valid(), 1);
        append(r, p, transmit ? dut.tx_event_cookie : dut.rx_event_cookie, 64);
        append(r, p, transmit ? dut.tx_event_sequence : dut.rx_event_sequence, 16);
        append(r, p, transmit ? dut.tx_event_type : dut.rx_event_type, 4);
        append(r, p, transmit ? dut.tx_event_path : dut.rx_event_path, 1);
        append(r, p, transmit ? wide_value(dut.tx_event_identity) : wide_value(dut.rx_event_identity), 80);
        append(r, p, model.epoch, 32);
        append(r, p, model.timeline, 64);
        require(p == 374, "record width");
        return r;
    }
    void queue(std::deque<Record>& q, bool transmit, bool flush) {
        const bool valid = transmit ? dut.tx_timestamp_valid : dut.rx_timestamp_valid;
        const bool ready = transmit ? dut.tx_timestamp_ready : dut.rx_timestamp_ready;
        const bool offered = transmit ? dut.tx_event_valid : dut.rx_event_valid;
        const bool accepting = transmit ? dut.tx_event_ready : dut.rx_event_ready;
        const Record head = copy_record(transmit ? dut.tx_timestamp_data : dut.rx_timestamp_data);
        require(valid == (!flush && !q.empty()), "queue valid");
        if (valid) {
            require(head == q.front(), "timestamp key/path/epoch/time mismatch");
            ++checked_records;
            if (!ready) ++held_heads;
        }
        const bool expected_ready = !flush && model.initialized && !model.time_overflow &&
            (q.size() < TEST_DEPTH || (valid && ready));
        require(accepting == expected_ready, "queue ready/backpressure mismatch");
        if (flush) {
            (transmit ? tx_flushed : rx_flushed) += static_cast<uint32_t>(q.size());
            q.clear();
        } else {
            if (valid && ready) q.pop_front();
            if (offered && accepting) { q.push_back(event(transmit)); ++captures; }
        }
    }
    void cycle(const Command* cmd = nullptr) {
        dut.clk = 0;
        dut.cmd_valid = cmd != nullptr;
        if (cmd) {
            dut.cmd_op = cmd->op;
            dut.cmd_seconds = cmd->seconds;
            dut.cmd_nanoseconds = cmd->nanos;
            wide(dut.cmd_delta_ns, static_cast<U128>(cmd->delta));
            dut.cmd_frequency_ppt = static_cast<uint64_t>(cmd->frequency);
            dut.cmd_epoch = cmd->epoch;
            dut.cmd_rate_96k = cmd->rate96;
            dut.cmd_time_valid = cmd->valid;
            dut.cmd_state = cmd->state;
        }
        dut.eval();
        const bool accept = cmd && dut.cmd_ready;
        const bool success = accept && cmd->error == 0;
        const bool load = success && cmd->op < 2;
        const bool flush = load || (success && cmd->op == 3 &&
            (cmd->epoch != model.epoch || (cmd->state == 6 && model.state != 6)));
        if (flush) ++flushes;
        if (dut.rx_event_valid && dut.rx_event_ready && dut.tx_event_valid && dut.tx_event_ready) ++simultaneous;
        queue(rx, false, flush); queue(tx, true, flush);
        if (dut.rx_event_dropped) ++rx_drops;
        if (dut.tx_event_dropped) ++tx_drops;
        const Model old = model;
        const bool snap = dut.snapshot_req_valid && dut.snapshot_req_ready;
        const auto old_snap_seconds = dut.snapshot_seconds;
        const auto old_snap_ns = dut.snapshot_nanoseconds;
        const auto old_snap_fraction = dut.snapshot_fraction;
        const auto old_snap_media = dut.snapshot_media;
        const auto old_snap_timeline = dut.snapshot_timeline;
        const auto old_snap_epoch = dut.snapshot_epoch;
        const auto old_snap_freq = dut.snapshot_frequency_ppt;
        const auto old_snap_state = dut.snapshot_state;
        const auto old_snap_time_valid = dut.snapshot_time_valid;
        const auto old_snap_media_valid = dut.snapshot_media_valid;
        const bool held_snap = dut.snapshot_valid && !dut.snapshot_ready && !snap;
        bool edge = false;
        if (!model.time_overflow) {
            const U128 next = model.time + model.inc;
            if ((next >> 32) > max_ns) { model.time_overflow = true; model.valid = false; }
            else {
                model.time = next;
                if (model.initialized && !model.media_overflow && (next >> 32) >= model.next_sample) {
                    if (model.media == max64) model.media_overflow = true;
                    else {
                        ++model.media;
                        edge = old.media_valid();
                        model.next_sample = ((U128{model.media} + 1) * billion + model.rate() - 1) / model.rate();
                    }
                }
            }
        }
        if (success) {
            if (cmd->op == 2) { model.frequency = cmd->frequency; model.inc = increment(cmd->frequency); }
            if (cmd->op == 0 || cmd->op == 3) {
                model.state = cmd->state; model.valid = cmd->valid; model.epoch = cmd->epoch;
                if (!cmd->valid) edge = false;
            }
            if (load) {
                if (cmd->op == 0) {
                    model.time = (U128{cmd->seconds} * billion + cmd->nanos) << 32;
                    model.rate96 = cmd->rate96;
                } else model.time = static_cast<U128>(static_cast<I128>(old.time) + cmd->delta * (I128{1} << 32));
                model.initialized = true; model.time_overflow = false;
                model.initialize_media(); edge = false;
            }
            if (flush) ++model.timeline;
        }
        dut.clk = 1; dut.eval();
        ++cycles;
        require(dut.seconds == (model.time >> 32) / billion, "seconds");
        require(dut.nanoseconds == (model.time >> 32) % billion, "nanoseconds");
        require(dut.fraction == static_cast<uint32_t>(model.time), "fraction");
        require(wide_value(dut.now_ns) == model.time >> 32, "80-bit integer nanoseconds");
        require(dut.media_time == model.media, "media counter");
        require(dut.sample_edge == edge, "sample edge");
        require(dut.time_valid == model.time_valid() && dut.media_valid == model.media_valid(), "validity gating");
        require(dut.time_overflow == model.time_overflow && dut.media_overflow == model.media_overflow, "overflow gating");
        require(dut.clock_state == model.state && dut.epoch == model.epoch && dut.timeline == model.timeline, "state/epoch/timeline");
        require(dut.increment_q32 == model.inc && dut.frequency_ppt == static_cast<uint64_t>(model.frequency), "frequency action");
        require(dut.clock_step == load && dut.timestamp_flush == flush, "step/flush pulse");
        require(dut.rx_queue_level == rx.size() && dut.tx_queue_level == tx.size(), "queue level");
        require(dut.rx_overflow_count == rx_drops && dut.tx_overflow_count == tx_drops, "drop reporting");
        require(dut.rx_flushed_count == rx_flushed && dut.tx_flushed_count == tx_flushed, "flush accounting");
        require(dut.rx_overflow == (rx_drops != 0) && dut.tx_overflow == (tx_drops != 0), "overflow sticky");
        if (edge) {
            ++samples;
            const U128 boundary = (U128{model.media} * billion + model.rate() - 1) / model.rate();
            require((old.time >> 32) < boundary && (model.time >> 32) >= boundary, "sample ceil alignment");
            require(model.time - (boundary << 32) < old.inc, "sample alignment exceeds one reference cycle");
        }
        if (accept) {
            ++commands;
            if (cmd->error != 0) ++rejected;
            require(dut.cmd_rsp_valid && dut.cmd_rsp_error == cmd->error, "command result");
        }
        if (snap) {
            ++snapshots;
            require(dut.snapshot_valid && dut.snapshot_seconds == (old.time >> 32) / billion &&
                dut.snapshot_nanoseconds == (old.time >> 32) % billion &&
                dut.snapshot_fraction == static_cast<uint32_t>(old.time) && dut.snapshot_media == old.media &&
                dut.snapshot_timeline == old.timeline && dut.snapshot_epoch == old.epoch &&
                dut.snapshot_frequency_ppt == static_cast<uint64_t>(old.frequency) && dut.snapshot_state == old.state &&
                dut.snapshot_time_valid == old.time_valid() && dut.snapshot_media_valid == old.media_valid(), "coherent snapshot");
        }
        if (held_snap) require(dut.snapshot_valid && dut.snapshot_seconds == old_snap_seconds &&
            dut.snapshot_nanoseconds == old_snap_ns && dut.snapshot_fraction == old_snap_fraction &&
            dut.snapshot_media == old_snap_media && dut.snapshot_timeline == old_snap_timeline &&
            dut.snapshot_epoch == old_snap_epoch && dut.snapshot_frequency_ppt == old_snap_freq &&
            dut.snapshot_state == old_snap_state && dut.snapshot_time_valid == old_snap_time_valid &&
            dut.snapshot_media_valid == old_snap_media_valid, "snapshot changed while held");
    }
    void run(unsigned count) { for (unsigned i = 0; i < count; ++i) cycle(); }
    void seed(uint64_t seconds, uint32_t ns, bool rate, bool valid = true, unsigned state = 1, unsigned error = 0) {
        Command c; c.op = 0; c.seconds = seconds; c.nanos = ns; c.rate96 = rate;
        c.valid = valid; c.state = state; c.error = error;
        const auto before = commands;
        for (unsigned attempts = 0; commands == before; ++attempts) {
            require(attempts < 1000, "seed command timed out"); cycle(&c);
        }
    }
    void frequency(int64_t frequency, unsigned error = 0) {
        Command c; c.op = 2; c.frequency = frequency; c.error = error;
        const auto before = commands;
        for (unsigned attempts = 0; commands == before; ++attempts) {
            require(attempts < 1000, "frequency command timed out");
            cycle(&c);
        }
    }
    void state(unsigned state, bool valid = true, unsigned error = 0, uint32_t epoch = 1) {
        Command c; c.op = 3; c.state = state; c.valid = valid; c.error = error;
        c.rate96 = model.rate96; c.epoch = epoch; cycle(&c);
    }
    void step(I128 delta, unsigned error = 0) {
        Command c; c.op = 1; c.delta = delta; c.error = error;
        const auto before = commands;
        for (unsigned attempts = 0; commands == before; ++attempts) {
            require(attempts < 1000, "step command timed out"); cycle(&c);
        }
    }
    void events(uint64_t cookie) {
        dut.rx_event_cookie = cookie;
        dut.tx_event_cookie = cookie + 1000;
        dut.rx_event_sequence = static_cast<uint16_t>(cookie);
        dut.tx_event_sequence = static_cast<uint16_t>(cookie + 10);
        dut.rx_event_path = cookie & 1;
        dut.tx_event_path = (cookie + 1) & 1;
        dut.rx_event_type = cookie & 15;
        dut.tx_event_type = (cookie + 1) & 15;
        wide(dut.rx_event_identity, (U128{0xabcd} << 64) | cookie);
        wide(dut.tx_event_identity, (U128{0x1234} << 64) | (cookie + 100));
    }
};

int main(int argc, char** argv) {
    try {
        Verilated::commandArgs(argc, argv);
        require(argc == 2, "usage: clock_tb rust-fixtures.txt");
        Test t;
        t.step(1, 4); t.state(2, true, 4);
        Command unknown; unknown.op = 7; unknown.error = 1; t.cycle(&unknown);
        std::ifstream fixtures(argv[1]);
        require(fixtures.good(), "missing Rust fixtures");
        std::string op;
        unsigned fixture_seeds = 0, rust_steps = 0, rust_frequencies = 0, rust_states = 0;
        while (fixtures >> op) {
            if (op == "SEED") {
                uint64_t seconds, media; uint32_t ns; unsigned rate, overflow;
                fixtures >> seconds >> ns >> rate >> media >> overflow;
                t.reset(); t.seed(seconds, ns, rate != 0);
                require(t.dut.media_time == media && t.dut.media_overflow == overflow, "Rust PtpTimestamp media fixture");
                t.run(3000); ++fixture_seeds;
            } else if (op == "FREQUENCY") {
                int64_t frequency; uint64_t inc;
                fixtures >> frequency >> inc;
                t.frequency(frequency);
                require(t.dut.increment_q32 == inc, "Rust FrequencyAdjust fixture");
                ++rust_frequencies;
            } else if (op == "STEP") {
                int64_t delta; fixtures >> delta;
                t.step(delta); ++rust_steps;
            } else if (op == "STATE") {
                unsigned state, valid; fixtures >> state >> valid;
                // A real machine's claiming/master state needs its RTC action
                // applied first; this stream starts from an initialized clock.
                t.state(state, valid != 0); ++rust_states;
            } else if (op == "LOCAL") {
                t.reset(); t.seed(1790000000, 30000000, true, false);
            } else throw std::runtime_error("unknown fixture: " + op);
        }
        require(fixtures.eof(), "fixture parse failure");
        require(fixture_seeds >= 20 && rust_steps != 0 && rust_frequencies != 0 && rust_states != 0, "incomplete real Rust fixture coverage");

        for (bool rate96 : {false, true}) {
            t.reset(); t.seed(1790000000, 999500000, rate96);
            for (int64_t frequency : {int64_t{0}, int64_t{200000000}, int64_t{-200000000},
                int64_t{500000000}, int64_t{-500000000}, int64_t{1}, int64_t{-1}, int64_t{0}}) {
                t.frequency(frequency); t.run(50000);
            }
            t.state(3); // holdover preserves frequency, phase and sample counter
            t.run(50000);
            t.state(0, false); t.run(8000); t.state(1); t.run(8000);
            t.state(2); t.run(8000);
            t.state(4); t.step(-1000, 2); t.seed(1, 0, rate96, true, 1, 2);
            t.state(5); t.step(1000, 2); t.frequency(200000000); t.run(8000);
            t.state(1); t.step(-1000); t.run(3000); t.step(100000);
            t.frequency(500000001, 5); t.frequency(-500000001, 5);
            t.frequency(std::numeric_limits<int64_t>::min(), 5);
            t.frequency(std::numeric_limits<int64_t>::max(), 5);
            t.seed(uint64_t{1} << 48, 0, rate96, true, 1, 3);
            t.seed(0, billion, rate96, true, 1, 3);
            t.state(5, false, 7); t.state(7, true, 7);
            t.seed(10, 0, rate96, true, 6, 7);
            t.state(6, false); t.run(3000); t.seed(0, 0, rate96, false);
            t.step(-100000, 3); t.step(I128{1} << 100, 3); t.step(-(I128{1} << 100), 3);
            t.state(3, false, 7);
            t.seed((uint64_t{1} << 48) - 1, 999999990, rate96);
            t.step(100000, 3); t.run(4); t.state(2, true, 4); t.step(-1, 4);
            t.seed(10, 0, rate96);
            Command wrong_rate; wrong_rate.op = 3; wrong_rate.rate96 = !rate96; wrong_rate.error = 6;
            t.cycle(&wrong_rate);
            // Command result backpressure holds both valid and error.
            t.cycle();
            t.dut.cmd_rsp_ready = 0; t.frequency(600000000, 5);
            Command blocked; blocked.op = 0; blocked.seconds = 999;
            for (unsigned i = 0; i < 20; ++i) {
                t.cycle(&blocked);
                require(t.dut.cmd_rsp_valid && t.dut.cmd_rsp_error == 5, "held command response");
            }
            t.dut.cmd_rsp_ready = 1; t.cycle();
            t.dut.snapshot_req_valid = 1; t.dut.snapshot_ready = 0; t.cycle();
            t.run(100); t.step(-1000); t.run(100);
            t.dut.snapshot_req_valid = 0; t.dut.snapshot_ready = 1; t.cycle();

            t.dut.rx_event_valid = t.dut.tx_event_valid = 1;
            for (unsigned i = 0; i < TEST_DEPTH; ++i) { t.events(i); t.cycle(); }
            t.events(999); t.run(40); // held producer and held queue heads
            t.dut.rx_event_dropped = t.dut.tx_event_dropped = 1; t.cycle();
            t.dut.rx_event_dropped = t.dut.tx_event_dropped = 0;
            t.dut.rx_timestamp_ready = t.dut.tx_timestamp_ready = 1;
            for (unsigned i = 0; i < 300; ++i) { t.events(2000 + i); t.cycle(); }
            t.dut.rx_timestamp_ready = t.dut.tx_timestamp_ready = 0;
            t.state(1, true, 0, 2); // epoch flush without time or sample step
            t.events(5000); t.cycle(); t.step(1); t.events(6000); t.cycle();
            t.dut.rx_event_valid = t.dut.tx_event_valid = 0;
            t.dut.rx_timestamp_ready = t.dut.tx_timestamp_ready = 1; t.run(TEST_DEPTH + 2);
            t.seed(10, 0, rate96, false);
            t.dut.rx_event_valid = t.dut.tx_event_valid = 1; t.events(7000); t.cycle();
            t.dut.rx_event_valid = t.dut.tx_event_valid = 0; t.run(2); // validity flag travels with local acquisition timestamps
        }
        // Last representable media sample at 96 kHz must never wrap to zero.
        t.reset();
        const U128 last = U128{max64} * billion / 96000;
        t.seed(static_cast<uint64_t>(last / billion), static_cast<uint32_t>(last % billion), true);
        t.run(3000);
        require(t.dut.media_overflow && !t.dut.media_valid && t.dut.time_valid, "media overflow must preserve PTP time");
        // Reset invalidates queued events even when their heads are held.
        t.dut.rx_event_valid = t.dut.tx_event_valid = 1; t.events(8000);
        t.dut.rx_timestamp_ready = t.dut.tx_timestamp_ready = 0; t.cycle(); t.reset(); t.cycle();
        require(!t.dut.rx_timestamp_valid && !t.dut.tx_timestamp_valid, "reset queue flush");

        std::cout << "{\"result\":\"pass\",\"reference_hz\":" << TEST_REF_HZ << ",\"queue_depth\":" << TEST_DEPTH
            << ",\"cycles\":" << t.cycles << ",\"sample_edges\":" << t.samples << ",\"rust_seed_vectors\":" << fixture_seeds
            << ",\"rust_step_actions\":" << rust_steps << ",\"rust_frequency_actions\":" << rust_frequencies
            << ",\"rust_state_actions\":" << rust_states << ",\"commands\":" << t.commands << ",\"rejected_commands\":" << t.rejected
            << ",\"timestamp_captures\":" << t.captures << ",\"timestamp_head_comparisons\":" << t.checked_records
            << ",\"held_head_comparisons\":" << t.held_heads << ",\"simultaneous_rx_tx\":" << t.simultaneous
            << ",\"timeline_flushes\":" << t.flushes << ",\"snapshots\":" << t.snapshots << "}\n";
        return 0;
    } catch (const std::exception& error) {
        std::cerr << "FAIL " << error.what() << '\n';
        return 1;
    }
}
