#include "Vtunnel_media_axi.h"
#include "verilated.h"
#include <array>
#include <cstdint>
#include <cstdlib>
#include <iostream>
#include <stdexcept>
#include <string>
#include <vector>

static void check(bool condition, const std::string &message) {
    if (!condition) throw std::runtime_error(message);
}
class Bus {
public:
    Vtunnel_media_axi dut;
    uint64_t cycles = 0;
    void tick() {
        dut.clk = 0; dut.eval();
        dut.clk = 1; dut.eval();
        dut.clk = 0; dut.eval();
        ++cycles;
        check(!Verilated::gotFinish(), "unexpected simulation finish");
    }
    void idle(unsigned count=1) { while (count--) tick(); }
    void reset() {
        dut.aresetn = 0;
        dut.s_axi_awvalid = dut.s_axi_wvalid = dut.s_axi_arvalid = 0;
        dut.s_axi_bready = dut.s_axi_rready = 0;
        idle(4); dut.aresetn = 1; idle(2);
    }
    // Signed gap: positive AW first, negative W first. Collect each handshake independently.
    void write(uint32_t address, uint32_t data, uint8_t strobe=15,
               uint8_t response=0, int gap=0, unsigned stall=0) {
        dut.s_axi_awaddr = address; dut.s_axi_wdata = data; dut.s_axi_wstrb = strobe;
        dut.s_axi_bready = 0;
        bool aw = false, w = false;
        for (unsigned n=0; n<2000 && !(aw && w); ++n) {
            dut.s_axi_awvalid = !aw && (gap >= 0 || n >= unsigned(-gap));
            dut.s_axi_wvalid = !w && (gap <= 0 || n >= unsigned(gap));
            dut.eval();
            bool take_aw = dut.s_axi_awvalid && dut.s_axi_awready;
            bool take_w = dut.s_axi_wvalid && dut.s_axi_wready;
            tick(); aw |= take_aw; w |= take_w;
            if (!(aw && w)) check(!dut.s_axi_bvalid, "B before both AW and W");
        }
        check(aw && w, "write channel timeout");
        dut.s_axi_awvalid = dut.s_axi_wvalid = 0;
        for (unsigned n=0; !dut.s_axi_bvalid && n<2000; ++n) tick();
        check(dut.s_axi_bvalid, "B timeout");
        check(dut.s_axi_bresp == response, "unexpected B response at " + std::to_string(address));
        for (unsigned n=0; n<stall; ++n) {
            tick();
            check(dut.s_axi_bvalid && dut.s_axi_bresp == response, "B changed under backpressure");
            check(!dut.s_axi_awready && !dut.s_axi_wready, "accepted extra write while B blocked");
        }
        dut.s_axi_bready = 1; tick(); dut.s_axi_bready = 0;
    }
    uint32_t read(uint32_t address, uint8_t response=0, unsigned stall=0) {
        dut.s_axi_araddr = address; dut.s_axi_arvalid = 1; dut.s_axi_rready = 0;
        bool accepted = false;
        for (unsigned n=0; n<2000 && !accepted; ++n) {
            dut.eval(); accepted = dut.s_axi_arready; tick();
        }
        dut.s_axi_arvalid = 0;
        check(accepted, "AR timeout");
        for (unsigned n=0; !dut.s_axi_rvalid && n<2000; ++n) tick();
        check(dut.s_axi_rvalid && dut.s_axi_rresp == response, "unexpected R response");
        const uint32_t value = dut.s_axi_rdata;
        for (unsigned n=0; n<stall; ++n) {
            tick();
            check(dut.s_axi_rvalid && dut.s_axi_rdata == value && dut.s_axi_rresp == response,
                  "R changed under backpressure");
            check(!dut.s_axi_arready, "accepted extra read while R blocked");
        }
        dut.s_axi_rready = 1; tick(); dut.s_axi_rready = 0;
        return value;
    }
    void stage64(uint32_t address, uint64_t value) {
        write(address, uint32_t(value)); write(address+4, uint32_t(value >> 32));
    }
    uint64_t read64(uint32_t address) { auto lo=read(address); return uint64_t(read(address+4))<<32 | lo; }
    void wait_status(uint32_t mask, uint32_t expected) {
        for (unsigned n=0; n<10000; ++n) if ((read(0xc)&mask)==expected) return;
        throw std::runtime_error("core status timeout mask=" + std::to_string(mask));
    }
    void time(uint64_t ns, bool valid=true) { stage64(0x30, ns); write(0x38, valid); }
    void arm() {
        write(0x40, 42); write(0x44, 7); stage64(0x48, 0); write(0x50,1);
        wait_status(1,0); idle(4); check(!(read(0xc)&128), "config rejected");
    }
    void packet(const std::vector<uint8_t> &bytes, bool frame_ok=true, uint64_t arrival=0) {
        stage64(0x60,arrival); write(0x68,frame_ok ? 2 : 0);
        for (size_t i=0; i<bytes.size(); ++i) {
            wait_status(2,0); write(0x6c,bytes[i] | ((i+1==bytes.size())?256:0));
        }
        wait_status(2,0); idle(100);
    }
};

static void protocol(Bus &b) {
    check(b.read(0)==0x544d4531, "signature");
    check(b.read(4)==0x10000 && b.read(8)==31, "ABI/capabilities");
    b.write(0x40,0x11223344,15,0,7,12);
    b.write(0x40,0xaabbccdd,5,0,-7,8);
    check(b.read(0x40,0,15)==0x11bb33dd, "byte strobe merge");
    b.write(0x40,0xffffffff,0); check(b.read(0x40)==0x11bb33dd,"zero strobe");
    b.write(0x41,1,15,2); b.read(1,2,8);
    b.write(0xffc,1,15,2); b.read(0xffc,2);
    b.write(0,1,15,2); b.read(0x50,2);
    b.write(0x50,1,1,2); b.write(0x10,0,15,2);
    b.write(0xb0,1,15,2); b.write(0xbc,1,15,2);
    b.write(0x44,0x10000); b.write(0x50,1,15,2);
    b.write(0x10,1,15,0,0,12); // reset must preserve its B response
    check(b.read(0xc)==0 && b.read(0x40)==0,"software reset state");
    b.time(0x1122334455667788ULL);
    b.write(0xc0,1); auto seq=b.read(0xc4);
    check(b.read(0xc8)==0x55667788,"snapshot low");
    b.time(0xabcdef0198765432ULL);
    check(b.read(0xcc)==0x11223344 && b.read(0xc4)==seq,"coherent frozen snapshot");
    b.write(0xc0,1); check(b.read64(0xc8)==0xabcdef0198765432ULL,"new snapshot");
    b.write(0x10,1);
#ifdef BOARD_PROTOCOL_STUB
    // All core inputs are blocked while time_valid is low. Accepted values must survive staging changes.
    b.write(0x40,42); b.write(0x44,7); b.stage64(0x48,24); b.write(0x50,1);
    b.write(0x50,1,15,2); b.write(0x40,99); b.stage64(0x48,48);
    b.stage64(0x60,0x1020304050607080ULL); b.write(0x68,2); b.write(0x6c,0x5a);
    b.write(0x6c,0xff,15,2); b.stage64(0x60,99); b.write(0x68,1);
    b.stage64(0x70,123); b.write(0x78,1); b.write(0x78,1,15,2); b.stage64(0x70,456);
    b.write(0x80,0xfedcba); b.write(0x84,0x10001); b.stage64(0x88,0x123456789ULL);
    b.write(0x90,1); b.write(0x90,1,15,2); b.write(0x80,0x123456); b.stage64(0x88,99);
    check((b.read(0xc)&15)==15,"pending command bits"); b.idle(50);
    b.time(0); b.wait_status(15,0); b.wait_status(48,48);
    check(b.read(0xb8)==0x5a,"queued RX byte");
    check(b.read(0xa0)==0xfffedcba && b.read(0xa4)==0x10001 && b.read64(0xa8)==0x123456789ULL,
          "immutable pending sample");
    b.idle(30); check(b.read(0xb8)==0x5a && b.read(0xa0)==0xfffedcba,"held output heads");
    b.write(0xc0,1); check(b.read(0x124)==4 && b.read(0x12c)==1,"busy rejection/completion counters");
    b.write(0xb0,1); b.write(0xbc,1);
    // Metadata from the first byte must persist after software changes the staging registers.
    b.write(0x6c,0x1a5); b.wait_status(2,0); b.wait_status(32,32);
    check(b.read(0xb8)==0x1a5,"last byte"); b.write(0xbc,1);
    b.write(0xc0,1); check(b.read(0x100)==1,"stub packet completion");
#endif
    b.write(0x10,1); b.write(0xc0,1);
    check(b.read(0x124)==0 && b.read(0x12c)==0,"reset counters");
    std::cout << "PASS AXI channels, byte strobes, errors, backpressure, snapshot, reset" << std::endl;
}

#ifdef BOARD_PROTOCOL_STUB
static void reset_under_backpressure(Bus &b) {
    enum class ResetCase { HeldRead, ConcurrentRead, External };
    for (auto kind : {ResetCase::HeldRead, ResetCase::ConcurrentRead, ResetCase::External}) {
        b.write(0x10,1);
        // Fill both output heads, then block every core input and fill all four slots.
        b.time(0x1122334455667788ULL);
        b.write(0x40,42); b.write(0x44,7); b.stage64(0x48,24);
        b.stage64(0x60,0x1020304050607080ULL); b.write(0x68,3); b.write(0x6c,0x5a);
        b.write(0x80,0xfedcba); b.write(0x84,0x10001); b.stage64(0x88,0x123456789ULL);
        b.write(0x90,1); b.wait_status(48,48);
        b.time(0x1122334455667788ULL,false);
        b.write(0x50,1); b.write(0x6c,0x1a5);
        b.stage64(0x70,123); b.write(0x78,1); b.write(0x90,1);
        b.write(0x50,1,15,2); b.write(0xc0,1);
        const uint32_t status = b.read(0xc);
        check(status == 0x13f,"reset fixture: four pending slots, two held heads, open RX packet");
        check(b.read(0xa0)==0xfffedcba && b.read(0xb8)==0x5a,"reset fixture held heads");
        check(b.read(0xc4)==1 && b.read64(0xc8)==0x1122334455667788ULL && b.read(0x124)==1,
              "reset fixture nonzero snapshot/counter");

        const bool held_read = kind == ResetCase::HeldRead;
        const bool external = kind == ResetCase::External;
        const uint32_t expected_data = held_read ? 0 : status;
        const uint8_t expected_resp = held_read ? 2 : 0;
        b.dut.s_axi_awaddr = external ? 0x40 : 0x10;
        b.dut.s_axi_wdata = external ? 99 : 1;
        b.dut.s_axi_wstrb = 15;
        b.dut.s_axi_awvalid = b.dut.s_axi_wvalid = 1;
        b.dut.s_axi_araddr = held_read ? 0xffc : 0xc;
        b.dut.s_axi_arvalid = held_read;
        b.dut.s_axi_bready = b.dut.s_axi_rready = 0;
        b.dut.eval();
        check(b.dut.s_axi_awready && b.dut.s_axi_wready && b.dut.s_axi_arready,
              "reset fixture bus ready");
        b.tick(); // Accept AW/W and, in HeldRead, an error read before RESET executes.
        b.dut.s_axi_awvalid = b.dut.s_axi_wvalid = 0;
        check(!b.dut.s_axi_bvalid,"write response before buffered AW/W execute");
        b.dut.s_axi_arvalid = !held_read;
        b.dut.eval();
        check(held_read || b.dut.s_axi_arready,"concurrent RESET read ready");
        b.tick(); // Execute RESET and accept the concurrent read on the same edge.
        b.dut.s_axi_arvalid = 0;
        check(b.dut.s_axi_bvalid && b.dut.s_axi_bresp==0,"reset fixture B response");
        check(b.dut.s_axi_rvalid && b.dut.s_axi_rresp==expected_resp &&
              b.dut.s_axi_rdata==expected_data,"read accepted with/before RESET has pre-reset response");

        if (external) {
            b.dut.aresetn = 0; b.tick();
            check(!b.dut.s_axi_bvalid && !b.dut.s_axi_rvalid && !b.dut.s_axi_awready &&
                  !b.dut.s_axi_wready && !b.dut.s_axi_arready,"external reset clears responses and bus");
            b.dut.aresetn = 1; b.idle(2);
        } else {
            for (unsigned n=0; n<12; ++n) {
                b.tick(); // Includes the media/core reset edge while both responses are held.
                check(b.dut.s_axi_bvalid && b.dut.s_axi_bresp==0 && b.dut.s_axi_rvalid &&
                      b.dut.s_axi_rresp==expected_resp && b.dut.s_axi_rdata==expected_data,
                      "software RESET changed accepted B/R under backpressure");
                check(!b.dut.s_axi_awready && !b.dut.s_axi_wready && !b.dut.s_axi_arready,
                      "software RESET accepted extra request while responses held");
            }
            b.dut.s_axi_rready = 1; b.tick(); b.dut.s_axi_rready = 0;
            check(!b.dut.s_axi_rvalid,"held R response did not complete");
        }

        check(b.read(0xc)==0,"RESET did not flush pending slots, held heads, RX packet and time validity");
        for (uint32_t address : {0x30u,0x34u,0x40u,0x44u,0x48u,0x4cu,0x60u,0x64u,0x68u,
                                 0x70u,0x74u,0x80u,0x84u,0x88u,0x8cu,0xa0u,0xa4u,0xa8u,
                                 0xacu,0xb8u,0xc4u,0xc8u,0xccu}) {
            check(b.read(address)==0,"RESET did not clear staging/head/snapshot at " + std::to_string(address));
        }
        for (uint32_t address=0x100; address<=0x12c; address+=4)
            check(b.read(address)==0,"RESET did not clear frozen counters");
        if (!external) {
            check(b.dut.s_axi_bvalid && b.dut.s_axi_bresp==0,"RESET B did not survive independent post-reset reads");
            b.dut.s_axi_bready = 1; b.tick(); b.dut.s_axi_bready = 0;
            check(!b.dut.s_axi_bvalid,"held RESET B response did not complete");
        }
        b.time(0); b.idle(32);
        check(b.read(0xc)==64,"flushed commands or output heads reappeared after time became valid");
        b.write(0xc0,1);
        for (uint32_t address=0x100; address<=0x12c; address+=4)
            check(b.read(address)==0,"flushed command completed or active counter survived RESET");
    }
    std::cout << "PASS reset with four queued commands/two held heads, held and concurrent B/R, external bus reset" << std::endl;
}
#endif

#ifndef BOARD_PROTOCOL_STUB
static void roundtrip(Bus &b) {
    b.time(0); b.arm();
    const std::array<int32_t,6> samples = {0x123456,-0x123456,1,-1,0x7fffff,-0x800000};
    std::vector<uint8_t> packet = {0,0,0,7,0,0,0,42,0,0,0,0,0,0,0,0};
    for (auto value:samples) { auto v=uint32_t(value); packet.push_back(v>>16); packet.push_back(v>>8); packet.push_back(v); }
    b.packet(packet); b.packet(packet); b.packet(packet,false);
    b.write(0xc0,1);
    check(b.read(0x100)==1 && b.read(0x104)==1 && b.read(0x110)==1,"RX counters");
    for (uint64_t frame=0; frame<3; ++frame) {
        b.time(((16+frame)*31250+2)/3);
        b.stage64(0x70,16+frame); b.wait_status(4,0); b.write(0x78,1);
        for (unsigned channel=0; channel<2; ++channel) {
            b.wait_status(16,16);
            const auto data=b.read(0xa0), meta=b.read(0xa4); const auto time=b.read64(0xa8);
            check(data==uint32_t(samples[frame*2+channel]),"capture sample");
            check(meta==(channel | (channel==1?65536:0)) && time==16+frame,"capture metadata");
            b.idle(10); check(b.read(0xa0)==data && b.read64(0xa8)==time,"capture head stability");
            // Capture's presentation time includes L. Subtract L to recreate the source packet time.
            b.wait_status(8,0); b.write(0x80,data & 0xffffff); b.write(0x84,meta);
            b.stage64(0x88,time-16); b.write(0x90,1); b.write(0xb0,1);
        }
    }
    for (size_t i=0; i<packet.size(); ++i) {
        b.wait_status(32,32); const auto head=b.read(0xb8);
        check(head==(packet[i] | (i+1==packet.size()?256:0)),"TX byte at " + std::to_string(i));
        b.idle(5); check(b.read(0xb8)==head,"TX head stability"); b.write(0xbc,1);
    }
    b.idle(100); check(!(b.read(0xc)&32),"extra TX byte");
    b.write(0xc0,1); check(b.read(0x120)==0 && b.read(0x128)==0 && b.read(0x12c)==1,"TX/config counters");
    // A late copy must count as late after the already accepted packet is captured.
    b.packet(packet,true,1000000); b.write(0xc0,1); check(b.read(0x108)==1,"late counter");
    // Unsupported flow change must surface as a core configuration error without replacing the map.
    b.write(0x40,99); b.write(0x50,1); b.wait_status(1,0); b.idle(5);
    check(b.read(0xc)&128,"core config error sticky");
    b.write(0xc0,1); check(b.read(0x128)==1 && b.read(0x12c)==2,"rejected config counters");
    b.write(0x14,1); check(!(b.read(0xc)&128),"clear config error");
    b.time((21*31250+2)/3); b.stage64(0x70,21); b.write(0x78,1);
    for (unsigned channel=0; channel<2; ++channel) {
        b.wait_status(16,16);
        check(b.read(0xa0)==0 && b.read(0xa4)==(0x20000u | channel | (channel?0x10000u:0)),
              "missing capture data/flags");
        check(b.read64(0xa8)==21,"missing capture time"); b.write(0xb0,1);
    }
    std::cout << "PASS real-core RX -> capture -> source -> TX 34-byte roundtrip, counters, config error, missing frame" << std::endl;
}
#endif
int main(int argc,char **argv) {
    Verilated::commandArgs(argc,argv);
    try {
        Bus bus; bus.reset(); protocol(bus);
#ifdef BOARD_PROTOCOL_STUB
        reset_under_backpressure(bus);
#else
        roundtrip(bus);
#endif
        std::cout << "PASS total cycles " << bus.cycles << std::endl;
        return 0;
    } catch (const std::exception &e) { std::cerr << "FAIL " << e.what() << std::endl; return 1; }
}
