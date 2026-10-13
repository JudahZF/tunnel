// MDIO-level model of one TI DP83867IR in the RGZ (VQFN-48) package, from the
// data sheet SNLS484J (February 2015, revised June 2026):
// - section 7.4.2: Clause 22 frames (Table 7-2), extended registers through
//   REGCR 0x0D / ADDAR 0x0E with DEVAD 31 only (section 7.4.2.1);
// - section 7.5.5: hardware reset (all registers, straps re-latched), IEEE
//   software reset BMCR[15] (registers 0x00..0x0F), global software reset
//   CTRL[15] (all registers), software restart CTRL[14] (no register change);
// - section 6.7: no MDIO access for 195 us after reset (T1);
// - section 7.3.2.1: SFD variation reported in SKEW_FIFO 0x0055 per link;
// - section 8: reset values below (RGZ column, default straps).
// Registers that are not listed read 0. A write to one is counted, so a test
// can require none. Link negotiation is instant and happens only on cable up,
// auto-negotiation restart and reset, as a real PHY uses the advertisement.
#pragma once

#include <cstdint>
#include <map>
#include <string>
#include <vector>

namespace dp83867 {

constexpr int64_t SETTLE_FS = 195LL * 1000 * 1000 * 1000;  // T1 = 195 us

// One register with its reset value and the bits that a write changes.
struct Field {
    uint16_t reset = 0, writable = 0;
};

// Basic registers (Table 8-1 .. 8-27). BMCR 15 and 9 self-clear; CTRL is
// special-cased.
inline const std::map<unsigned, Field>& basic_fields() {
    static const std::map<unsigned, Field> fields = {
        {0x00, {0x1140, 0xffc0}},  // BMCR: AN enable and duplex by strap (1), speed MSB 1
        {0x01, {0x7949, 0x0000}},  // BMSR (link and AN complete are live bits)
        {0x02, {0x2000, 0x0000}},  // PHYIDR1: OUI bits 3..18
        {0x03, {0xa231, 0x0000}},  // PHYIDR2: OUI bits 19..24, model 0x23, revision 1
        {0x04, {0x01e1, 0xbdff}},  // ANAR: 10/100 by strap (ANEG_SEL 0), selector 1
        {0x05, {0x0000, 0x0000}},  // ANLPAR (live)
        {0x09, {0x0300, 0xff80}},  // CFG1: advertise 1000BASE-T full and half (RGZ)
        {0x0a, {0x0000, 0x0000}},  // STS1 (live)
        {0x0d, {0x0000, 0xc01f}},  // REGCR
        {0x0e, {0x0000, 0xffff}},  // ADDAR
        {0x10, {0x5048, 0xc7f7}},  // PHYCR: TX FIFO depth 1, MDI crossover 10 (RGZ)
        {0x11, {0x0002, 0x0000}},  // PHYSTS (live)
        {0x1f, {0x0000, 0x0000}},  // CTRL (bits 15 and 14 act and self-clear)
    };
    return fields;
}

// Extended registers (Tables 8-32 .. 8-45). RGMIIDCTL depends on straps
// (Tables 7-9, 7-10); the model takes it as a constructor value.
inline std::map<unsigned, Field> extended_fields(uint16_t rgmiidctl) {
    return {
        {0x0031, {0x1090, 0x0181}},  // CFG4
        {0x0032, {0x00d3, 0x00fb}},  // RGMIICTL: RGMII on, TX and RX clock delay on
        {0x0033, {0x0000, 0x0010}},  // RGMIICTL2
        {0x0055, {0x0000, 0x0000}},  // SKEW_FIFO (live)
        {0x0086, {rgmiidctl, 0x00ff}},  // RGMIIDCTL
        {0x00e9, {0x9f22, 0xffff}},  // SYNC_FIFO_CTRL
    };
}

// Abilities of the link partner, as ANLPAR/STS1 report them.
// leader: the local PHY resolves to 1000BASE-T leader (STS1 bit 14);
// skew: SKEW_FIFO of the link (CH_B 7:4, CH_A 3:0).
struct Partner {
    bool fd1000 = true, hd1000 = false, fd100 = true, hd100 = true, fd10 = true, hd10 = true;
    bool pause = true, leader = false;
    uint16_t skew = 0;
};

enum class Speed { none, s10, s100, s1000 };

struct Frame {
    bool read = false;
    unsigned phy = 0, reg = 0;
    uint16_t data = 0;
};

class Model {
public:
    Model(unsigned address, uint16_t rgmiidctl = 0x0077)
        : address_(address), rgmiidctl_(rgmiidctl) {
        hardware_reset();
    }

    // ---- Pins ----
    void set_reset_n(bool level, int64_t now_fs) {
        if (!level) {
            in_reset_ = true;
            hardware_reset();
        } else if (in_reset_) {
            in_reset_ = false;
            ready_at_ = now_fs + SETTLE_FS;
            negotiate();
        }
        if (in_reset_) release();
    }

    // MDC rising edge with the line level just before it. The PHY's output
    // for the next bit becomes valid 0..10 ns after this edge (section 6.8, T1);
    // the bench applies that delay to driving()/output().
    void mdc_rise(bool line, int64_t now_fs) {
        if (driving_) {
            shift_out();
            return;
        }
        const bool responsive = !in_reset_ && now_fs >= ready_at_;
        switch (state_) {
            case State::preamble:
                if (line) ++ones_;
                else if (ones_ >= 32) state_ = State::start;
                else {
                    if (ones_ > 0) ++short_preambles;
                    ones_ = 0;
                }
                break;
            case State::start:
                if (line) {
                    state_ = State::op;
                    count_ = 0;
                    op_ = 0;
                } else protocol_error("ST is not 01");
                break;
            case State::op:
                op_ = (op_ << 1) | (line ? 1U : 0U);
                if (++count_ == 2) {
                    if (op_ != 2 && op_ != 1) {
                        protocol_error("OP is not read or write");
                        break;
                    }
                    state_ = State::address;
                    count_ = 0;
                    phy_ = 0;
                    reg_ = 0;
                }
                break;
            case State::address:
                if (count_ < 5) phy_ = (phy_ << 1) | (line ? 1U : 0U);
                else reg_ = (reg_ << 1) | (line ? 1U : 0U);
                if (++count_ == 10) {
                    count_ = 0;
                    data_ = 0;
                    const bool mine = phy_ == address_;
                    if (mine && !responsive) ++ignored_frames;
                    selected_ = mine && responsive;
                    state_ = State::turnaround;
                }
                break;
            case State::turnaround:
                if (op_ == 1) {  // write: the station drives 1, 0
                    if (count_ == 0 && !line) protocol_error("write TA is not 10");
                    if (count_ == 1 && line) protocol_error("write TA is not 10");
                    if (++count_ == 2) {
                        state_ = State::data_in;
                        count_ = 0;
                    }
                } else {  // read: the PHY drives 0 for the second TA bit, then data
                    if (selected_) {
                        out_data_ = read_register(reg_);
                        frames.push_back({true, phy_, reg_, out_data_});
                        driving_ = true;
                        output_ = false;
                        out_count_ = 0;
                    }
                    state_ = State::skip;
                    count_ = 1;
                }
                break;
            case State::data_in:
                data_ = static_cast<uint16_t>((data_ << 1) | (line ? 1U : 0U));
                if (++count_ == 16) {
                    if (selected_) {
                        frames.push_back({false, phy_, reg_, data_});
                        write_register(reg_, data_);
                    }
                    finish();
                }
                break;
            case State::skip:  // the rest of a frame that this PHY does not answer
                if (++count_ == 18) finish();
                break;
        }
    }

    bool driving() const { return driving_; }
    bool output() const { return output_; }

    // ---- Link ----
    void set_cable(bool up, const Partner& partner) {
        cable_ = up;
        partner_ = partner;
        negotiate();
    }
    Speed speed() const { return speed_; }
    bool full_duplex() const { return full_duplex_; }
    bool link() const { return speed_ != Speed::none; }

    // A reset that the PHY makes without the station: IEEE (BMCR[15]) or
    // global (CTRL[15]), as a glitch would.
    void software_reset(bool global) { write_register(global ? 0x1f : 0x00, 0x8000); }

    // ---- Direct access for checks ----
    uint16_t basic(unsigned reg) const {
        const auto found = basic_.find(reg);
        return found == basic_.end() ? 0 : found->second;
    }
    uint16_t extended(unsigned reg) const {
        const auto found = extended_.find(reg);
        return found == extended_.end() ? 0 : found->second;
    }
    void set_extended_for_test(unsigned reg, uint16_t value) { extended_[reg] = value; }
    unsigned address() const { return address_; }

    std::vector<Frame> frames;
    std::vector<std::string> errors;
    uint64_t unmodeled_writes = 0, ignored_frames = 0, short_preambles = 0;
    uint64_t hardware_resets = 0, ieee_resets = 0, global_resets = 0, negotiations = 0;

private:
    enum class State { preamble, start, op, address, turnaround, data_in, skip };

    void protocol_error(const std::string& what) {
        errors.push_back(what);
        finish();
    }
    void finish() {
        state_ = State::preamble;
        ones_ = 0;
        count_ = 0;
        selected_ = false;
    }
    void release() {
        driving_ = false;
        output_ = true;
        finish();
    }
    void shift_out() {
        if (out_count_ == 16) {
            release();
            return;
        }
        output_ = ((out_data_ >> (15 - out_count_)) & 1U) != 0;
        ++out_count_;
    }

    void load(std::map<unsigned, uint16_t>& registers, const std::map<unsigned, Field>& fields,
              unsigned low, unsigned high) {
        for (const auto& [reg, field] : fields)
            if (reg >= low && reg <= high) registers[reg] = field.reset;
    }
    void hardware_reset() {
        ++hardware_resets;
        load(basic_, basic_fields(), 0x00, 0x1f);
        load(extended_, extended_fields(rgmiidctl_), 0x20, 0xffff);
        address_register_ = 0;
        bmsr_link_latch_ = false;
        negotiate_after_reset();
    }
    void negotiate_after_reset() {
        speed_ = Speed::none;
        negotiate();
    }

    uint16_t read_register(unsigned reg) {
        if (reg == 0x0e) return indirect_read();
        if (reg == 0x01) {
            uint16_t value = basic_[0x01];
            if (bmsr_link_latch_) value |= 0x0004;
            if (link()) value |= 0x0020;
            bmsr_link_latch_ = link();
            return value;
        }
        return basic(reg);
    }

    void write_register(unsigned reg, uint16_t value) {
        if (reg == 0x0e) {
            indirect_write(value);
            return;
        }
        if (reg == 0x1f) {
            if (value & 0x8000) {
                ++global_resets;
                load(basic_, basic_fields(), 0x00, 0x1f);
                load(extended_, extended_fields(rgmiidctl_), 0x20, 0xffff);
                address_register_ = 0;
                negotiate_after_reset();
            } else if (value & 0x4000) negotiate_after_reset();
            return;
        }
        const auto found = basic_fields().find(reg);
        if (found == basic_fields().end()) {
            ++unmodeled_writes;
            return;
        }
        if (reg == 0x00 && (value & 0x8000)) {
            ++ieee_resets;
            load(basic_, basic_fields(), 0x00, 0x0f);
            negotiate_after_reset();
            return;
        }
        const Field& field = found->second;
        basic_[reg] = static_cast<uint16_t>((basic_[reg] & ~field.writable) | (value & field.writable));
        if (reg == 0x00) {
            const bool restart = (value & 0x0200) != 0;
            basic_[0x00] &= static_cast<uint16_t>(~0x0200U);
            if (restart) negotiate_after_reset();
        }
    }

    // REGCR[15:14]: 00 address, 01 data, 10 data with increment, 11 data
    // with increment on write. Only DEVAD 31 is honoured.
    uint16_t indirect_read() {
        const uint16_t regcr = basic_[0x0d];
        const unsigned function = regcr >> 14;
        if ((regcr & 0x1f) != 0x1f) return 0;
        if (function == 0) return address_register_;
        const uint16_t value = indirect_target_read(address_register_);
        if (function == 2) ++address_register_;
        return value;
    }
    void indirect_write(uint16_t value) {
        const uint16_t regcr = basic_[0x0d];
        const unsigned function = regcr >> 14;
        if ((regcr & 0x1f) != 0x1f) return;
        if (function == 0) {
            address_register_ = value;
            return;
        }
        indirect_target_write(address_register_, value);
        if (function >= 2) ++address_register_;
    }
    uint16_t indirect_target_read(unsigned reg) {
        if (reg == 0x0d || reg == 0x0e) return 0;  // section 7.4.2.1: ignored
        if (reg < 0x20) return read_register(reg);
        return extended(reg);
    }
    void indirect_target_write(unsigned reg, uint16_t value) {
        if (reg == 0x0d || reg == 0x0e) return;
        if (reg < 0x20) {
            write_register(reg, value);
            return;
        }
        const auto fields = extended_fields(rgmiidctl_);
        const auto found = fields.find(reg);
        if (found == fields.end()) {
            ++unmodeled_writes;
            return;
        }
        extended_[reg] = static_cast<uint16_t>((extended_[reg] & ~found->second.writable) |
                                               (value & found->second.writable));
    }

    // Highest common ability: 1000 full, 1000 half, 100 full, 100 half,
    // 10 full, 10 half (IEEE 802.3 Annex 28B.3).
    void negotiate() {
        const Speed before = speed_;
        speed_ = Speed::none;
        full_duplex_ = false;
        basic_[0x05] = 0;
        basic_[0x0a] = 0;
        basic_[0x11] = 0x0002;
        extended_[0x55] = 0;
        const uint16_t bmcr = basic_[0x00], anar = basic_[0x04], cfg1 = basic_[0x09];
        if (cable_ && !in_reset_ && (bmcr & 0x1000)) {
            ++negotiations;
            const Partner& p = partner_;
            if ((cfg1 & 0x0200) && p.fd1000) { speed_ = Speed::s1000; full_duplex_ = true; }
            else if ((cfg1 & 0x0100) && p.hd1000) speed_ = Speed::s1000;
            else if ((anar & 0x0100) && p.fd100) { speed_ = Speed::s100; full_duplex_ = true; }
            else if ((anar & 0x0080) && p.hd100) speed_ = Speed::s100;
            else if ((anar & 0x0040) && p.fd10) { speed_ = Speed::s10; full_duplex_ = true; }
            else if ((anar & 0x0020) && p.hd10) speed_ = Speed::s10;
            basic_[0x05] = static_cast<uint16_t>(0x0001 | (p.pause ? 0x0400 : 0) | (p.fd100 ? 0x0100 : 0) |
                                                 (p.hd100 ? 0x0080 : 0) | (p.fd10 ? 0x0040 : 0) |
                                                 (p.hd10 ? 0x0020 : 0));
            basic_[0x0a] = static_cast<uint16_t>((p.fd1000 ? 0x0800 : 0) | (p.hd1000 ? 0x0400 : 0));
        }
        if (speed_ != Speed::none) {
            if (speed_ == Speed::s1000) {
                if (partner_.leader) basic_[0x0a] |= 0x4000;
                extended_[0x55] = partner_.skew;
            }
            const uint16_t code = speed_ == Speed::s1000 ? 2 : (speed_ == Speed::s100 ? 1 : 0);
            basic_[0x11] = static_cast<uint16_t>((code << 14) | (full_duplex_ ? 0x2000 : 0) | 0x0800 |
                                                 0x0400 | 0x0002);
        }
        if (before != Speed::none && speed_ == Speed::none) bmsr_link_latch_ = false;
    }

    unsigned address_;
    uint16_t rgmiidctl_;
    std::map<unsigned, uint16_t> basic_, extended_;
    uint16_t address_register_ = 0;
    bool in_reset_ = false;
    int64_t ready_at_ = 0;
    bool cable_ = false, full_duplex_ = false, bmsr_link_latch_ = false;
    Partner partner_;
    Speed speed_ = Speed::none;

    State state_ = State::preamble;
    unsigned ones_ = 0, count_ = 0, op_ = 0, phy_ = 0, reg_ = 0;
    uint16_t data_ = 0, out_data_ = 0;
    bool selected_ = false, driving_ = false, output_ = true;
    unsigned out_count_ = 0;
};

}  // namespace dp83867
