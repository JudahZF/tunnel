#include "Vtunnel_test_shell.h"
#include "verilated.h"
#include "../client/fixtures.h"
#include "../client/tunnel_bench.h"
#include <array>
#include <cstdint>
#include <iostream>
#include <stdexcept>
#include <string>

static uint64_t cycles = 0, writes = 0, reads = 0, held = 0, checks = 0;
static void require(bool ok, const std::string &why) {
    ++checks;
    if (!ok) throw std::runtime_error(why);
}
class Sim {
public:
    Vtunnel_test_shell top;
    void tick() { top.clk=0; top.eval(); top.clk=1; top.eval(); ++cycles; top.clk=0; top.eval(); }
    void idle(unsigned n) { while(n--) tick(); }
    Sim() { top.aresetn=0; idle(8); top.aresetn=1; idle(8); }
};
struct Bus {
    Sim &s;
    uint16_t &awaddr;
    uint8_t &awvalid, &awready;
    uint32_t &wdata;
    uint8_t &wstrb, &wvalid, &wready, &bresp, &bvalid, &bready;
    uint16_t &araddr;
    uint8_t &arvalid, &arready;
    uint32_t &rdata;
    uint8_t &rresp, &rvalid, &rready;
    void tick_until(const uint8_t &v, const std::string &why) {
        for (unsigned i=0; i<2000; ++i) { s.top.eval(); if(v) return; s.tick(); }
        throw std::runtime_error("timeout "+why);
    }
    void write(unsigned addr, uint32_t value, unsigned strobe=15, unsigned response=0) {
        ++writes;
        awaddr=static_cast<uint16_t>(addr); wdata=value; wstrb=static_cast<uint8_t>(strobe);
        bready=0;
        // Both orderings, with independent AW/W acceptance and held responses.
        if(writes%2) { awvalid=1; tick_until(awready,"AW"); s.tick(); awvalid=0; s.idle(3); wvalid=1; tick_until(wready,"W"); s.tick(); wvalid=0; }
        else { wvalid=1; tick_until(wready,"W"); s.tick(); wvalid=0; s.idle(4); awvalid=1; tick_until(awready,"AW"); s.tick(); awvalid=0; }
        tick_until(bvalid,"B"); require(bresp==response,"write response addr="+std::to_string(addr));
        for(unsigned i=0;i<3;++i) { s.tick(); require(bvalid && bresp==response,"held B"); ++held; }
        bready=1; s.tick(); bready=0; s.tick();
    }
    uint32_t read(unsigned addr, unsigned response=0) {
        ++reads;
        araddr=static_cast<uint16_t>(addr); arvalid=1; rready=0;
        tick_until(arready,"AR"); s.tick(); arvalid=0; tick_until(rvalid,"R");
        const uint32_t value=rdata;
        require(rresp==response,"read response addr="+std::to_string(addr));
        for(unsigned i=0;i<2;++i) { s.tick(); require(rvalid && rdata==value && rresp==response,"held R"); ++held; }
        rready=1; s.tick(); rready=0; s.tick(); return value;
    }
    uint32_t poll(unsigned addr, uint32_t mask, uint32_t value) {
        for(unsigned i=0;i<2000;++i) { const auto got=read(addr); if((got&mask)==value) return got; }
        throw std::runtime_error("poll timeout addr="+std::to_string(addr));
    }
};
#define BUS(prefix) Bus{s,s.top.prefix##_awaddr,s.top.prefix##_awvalid,s.top.prefix##_awready,s.top.prefix##_wdata,s.top.prefix##_wstrb,s.top.prefix##_wvalid,s.top.prefix##_wready,s.top.prefix##_bresp,s.top.prefix##_bvalid,s.top.prefix##_bready,s.top.prefix##_araddr,s.top.prefix##_arvalid,s.top.prefix##_arready,s.top.prefix##_rdata,s.top.prefix##_rresp,s.top.prefix##_rvalid,s.top.prefix##_rready}
static void stage(Bus &c,const std::array<uint32_t,12> &words) { for(unsigned i=0;i<words.size();++i)c.write(0x80+4*i,words[i]); }
static void command(Bus &c, const std::array<uint32_t,12> &words,unsigned error=0) { stage(c,words);c.write(0x40,1);c.poll(0x10,2,2);require(c.read(0x14)==error,"clock command error");c.write(0x40,2); }
static std::array<uint32_t,15> snapshot(Bus &c) { c.write(0x40,3);c.poll(0x10,4,4);std::array<uint32_t,15> v{};for(unsigned i=0;i<v.size();++i)v[i]=c.read(0x100+4*i);return v; }
static uint32_t queue_bits(const std::array<uint32_t,12> &v,unsigned start,unsigned width) {
    uint64_t value=v[start/32]; if(start%32+width>32)value|=uint64_t(v[start/32+1])<<32;
    return uint32_t((value>>(start%32)) & (width==32?0xffffffffull:((1ull<<width)-1)));
}
static int64_t delta(const std::array<uint32_t,15> &a,const std::array<uint32_t,15> &b) {
    const auto seconds_a=int64_t((uint64_t(a[1])<<32)|a[0]);
    const auto seconds_b=int64_t((uint64_t(b[1])<<32)|b[0]);
    return (seconds_a-seconds_b)*1000000000ll+int64_t(a[2])-b[2];
}
static void config(Bus &n,const bench_fixture &f) {
    const std::array<uint32_t,16> v={static_cast<uint32_t>(f.src_mac),static_cast<uint32_t>(f.src_mac>>32),static_cast<uint32_t>(f.dst_mac),static_cast<uint32_t>(f.dst_mac>>32),f.src_ip,f.dst_ip,uint32_t(f.src_port)|(uint32_t(f.dst_port)<<16),uint32_t(f.dscp)|(uint32_t(f.multicast)<<6)|128u|(uint32_t(f.tagged)<<9)|(uint32_t(f.path)<<10),84,f.epoch,1,0x200,0xc0000201,0xefd4802a,uint32_t(f.dst_port)|0xf0000,84};
    for(unsigned i=0;i<v.size();++i) { n.write(0x80+4*i,v[i]); }
    n.write(0x40,1);n.poll(0x10,3,2);require((n.read(0x10)&4)==0,"config error");n.write(0x40,2);
}
static void payload(Bus &n,const bench_fixture &f) {
    n.write(0xc4,f.id);n.write(0xc8,0x12345678);n.write(0xcc,0x9abcdef0);n.write(0xd0,0x1234);
    for(size_t i=0;i<(f.payload_bytes?f.payload_bytes:1);++i) {n.write(0xc0,f.payload_bytes?(uint32_t(f.payload[i])|((i+1==f.payload_bytes)?256u:0u)):768u);n.write(0x40,3);n.poll(0x10,8,0);}
}
static void frame(Bus &n,const bench_fixture &f) {
    for(size_t i=0;i<f.frame_bytes;++i) {n.poll(0x10,32,32);const auto head=n.read(0x60);require((head&255)==f.frame[i],"frame byte "+std::to_string(i)+" "+f.name);require(bool(head&256)==(i+1==f.frame_bytes),"frame last");require(bool(head&4096)==bool(f.path),"MAC path");require(n.read(0x64)==f.id,"MAC ID");require(n.read(0x68)==f.epoch,"MAC epoch");require(n.read(0x78)==0x1234,"80-bit TX time");n.write(0x40,7);}
}
static void rx(Bus &n,const bench_fixture &f,bool synthetic=true) {
    for(size_t i=0;i<(f.payload_bytes?f.payload_bytes:1);++i){n.poll(0x10,16,16);const auto h=n.read(0x100);require((h&255)==(f.payload_bytes?f.payload[i]:0),"RX byte");require(bool(h&256)==(i+1==(f.payload_bytes?f.payload_bytes:1)),"RX last");require(bool(h&1024)==(f.payload_bytes==0),"empty event");require((h&512)!=0,"RX checksum validated");require(bool(h&2048)==bool(f.path),"RX path");require((h>>12&63)==f.dscp,"RX DSCP");require(n.read(0x104)==f.id,"RX ID");if(synthetic)require(n.read(0x108)==0x87654321 && n.read(0x10c)==0xfedcba98 && n.read(0x110)==0xabcd,"80-bit arrival");n.write(0x40,4);}
}
static uint32_t client_read(void *context,unsigned offset) { return static_cast<Bus*>(context)->read(offset); }
static void client_write(void *context,unsigned offset,uint32_t value) { static_cast<Bus*>(context)->write(offset,value); }
int main(int argc,char **argv) {
    Verilated::commandArgs(argc,argv);
    try {
        Sim s;auto c=BUS(c);auto n=BUS(n);
        require(c.read(0)==0x54434b31 && n.read(0)==0x544e4c31,"signatures");
        c.write(0x80,0x11223344);c.write(0x80,0xaabbccdd,5);require(c.read(0x80)==0x11bb33dd,"byte strobes");
        c.write(0x81,0,15,2);c.read(1,2);c.read(0xffc,2);c.write(0xffc,0,15,2);c.write(0x40,1,1,2);c.write(0x40,0,15,2);c.write(0x40,5,15,2);
        n.write(0x40,3,15,2);n.write(0x40,0,15,2);n.write(0x40,1,1,2);n.read(1,2);n.read(0x100,2);
        std::array<uint32_t,12> v={0,0x12345678,0x100,999999000,0,0,0,0,0,0,7,0x1a};
        stage(c,v);c.write(0x40,1);c.write(0x40,1,15,2);c.write(0x84,0xdeadbeef);c.write(0xa8,0xdeadbeef);c.poll(0x10,2,2);require(c.read(0x14)==0,"seed");c.write(0x40,2);
        auto snap=snapshot(c);require(snap[8]==7,"immutable seed epoch");require(snap[1]==0x100,"full 48-bit seconds");require(snap[14]!=0,"full 80-bit now");
        s.idle(80);for(unsigned i=0;i<snap.size();++i)require(c.read(0x100+4*i)==snap[i],"held snapshot");c.write(0x40,3,15,2);c.write(0x40,4);
        v[0]=2;v[8]=100000000;v[9]=0;command(c,v);snap=snapshot(c);require(snap[10]==100000000,"frequency");require(snap[3]!=0,"fraction advances");c.write(0x40,4);
        // Both timestamp FIFOs, full queue refusal and immutable heads.
        for(unsigned j=0;j<2;++j){for(unsigned i=0;i<6;++i)c.write(0xc0+4*i,std::array<uint32_t,6>{0x55667788+j,0x11223344,0xabcd,0x12345,0x89abcdef,0x76543210}[i]);c.write(0x40,5);c.write(0x40,6);}
        require(c.read(0x20)==2 && c.read(0x24)==2,"queue depth");c.write(0x40,5,15,2);c.write(0x40,6,15,2);
        std::array<uint32_t,12> head{};for(unsigned i=0;i<head.size();++i)head[i]=c.read(0x180+4*i);require(queue_bits(head,198,32)==0x55667788 && queue_bits(head,230,32)==0x11223344 && queue_bits(head,262,16)==0xabcd,"queue full identity");require(queue_bits(head,113,32)==0x89abcdef && queue_bits(head,145,32)==0x76543210,"queue cookie");require(queue_bits(head,197,1)==1 && queue_bits(head,278,32)==7,"queue path/epoch");s.idle(100);for(unsigned i=0;i<head.size();++i)require(c.read(0x180+4*i)==head[i],"held queue head");
        c.write(0x40,9);c.write(0x40,10);require(c.read(0x28)==1 && c.read(0x2c)==1,"loss counters");
        auto before_step=snapshot(c);c.write(0x40,4);
        v[0]=1;v[4]=500000000;v[5]=v[6]=v[7]=0;stage(c,v);c.write(0x40,1);c.write(0x90,0xf0000000);c.write(0x9c,0xffffffff);c.poll(0x10,2,2);require(c.read(0x14)==0,"immutable positive step");c.write(0x40,2);
        auto after_step=snapshot(c);c.write(0x40,4);require(delta(after_step,before_step)>499000000 && delta(after_step,before_step)<501000000,"exact step command delivered unchanged");require(c.read(0x20)==0 && c.read(0x24)==0,"step flush");require(c.read(0x30)==2 && c.read(0x34)==2,"flush counts");
        v[4]=uint32_t(-500000000);v[5]=v[6]=v[7]=0xffffffff;command(c,v);
        v[0]=3;v[11]=0x1d;command(c,v);v[0]=1;command(c,v,2);v[0]=3;v[11]=0x1a;v[10]=8;command(c,v);
        n.write(0x40,1);n.poll(0x10,3,2);require((n.read(0x10)&4)!=0,"invalid network config response");n.write(0x40,2);n.write(0x40,3,15,2);n.write(0x9c,0x80000000);n.write(0x40,1,15,2);
        n.write(0x44,3);n.write(0xd4,0x87654321);n.write(0xd8,0xfedcba98);n.write(0xdc,0xabcd);
        for(const auto &f:bench_fixtures){config(n,f);payload(n,f);frame(n,f);rx(n,f);}
        require(n.read(0x14)==BENCH_FIXTURE_COUNT && n.read(0x20)==BENCH_FIXTURE_COUNT,"accepted frames");
        const auto &f=bench_fixtures[2];
        config(n,f);n.write(0xc0,0x55);n.write(0x40,3);n.write(0x40,1,15,2);n.write(0x40,5);n.poll(0x10,0x130,0);
        n.write(0x44,11);payload(n,f);frame(n,f);s.idle(10);require(n.read(0x24)==1 && (n.read(0x48)>>4)==11,"UDP corruption rejected");
        n.write(0x44,7);payload(n,f);frame(n,f);s.idle(10);require(n.read(0x24)==2 && (n.read(0x48)>>4)==1,"FCS injection rejected");
        n.write(0x44,3);payload(n,f);frame(n,f);n.poll(0x10,16,16);const auto held_rx=n.read(0x100);s.idle(80);require(n.read(0x100)==held_rx,"held RX");
        const auto good=n.read(0x20);const auto bad=n.read(0x24);const auto txgood=n.read(0x14);
        v[0]=1;v[4]=100;v[5]=v[6]=v[7]=0;command(c,v);n.poll(0x10,0x120,0);require((n.read(0x10)&16)==0,"step removes held RX");require(n.read(0x20)==good && n.read(0x24)==bad && n.read(0x14)==txgood,"step preserves counters");
        // Partial MAC stream is killed; receiver re-arms before a new first byte.
        payload(n,f);n.poll(0x10,32,32);n.write(0x40,7);require(n.read(0x7c)==1,"partial stream");v[0]=3;v[10]=9;command(c,v);n.poll(0x10,0x130,0);require(n.read(0x7c)==0,"epoch removes partial stream");
        payload(n,f);frame(n,f);rx(n,f);require(n.read(0x20)==good+1,"config preserved after epoch");
        n.write(0xc0,0x22);n.write(0x40,3);n.write(0x40,5);s.idle(10);require(n.read(0x3c)>0 && n.read(0x7c)==0,"explicit stream abort");
        payload(n,f);n.poll(0x10,32,32);n.write(0x40,7);n.write(0x40,7);n.write(0x40,5);n.poll(0x10,0x130,0);require(n.read(0x7c)==0,"abort partial MAC stream");payload(n,f);frame(n,f);rx(n,f);
        n.write(0x40,6);n.poll(0x10,0x130,0);require(n.read(0x20)==good+2 && n.read(0x24)==bad,"soft reset preserves diagnostics");
        // Fill both TX slots with MAC held, then fill both RX slots and reject a third.
        payload(n,f);payload(n,f);n.write(0x40,3,15,2);frame(n,f);frame(n,f);
        payload(n,f);frame(n,f);s.idle(20);require(n.read(0x28)==1 && n.read(0x24)==bad+1,"bounded RX overflow");
        rx(n,f);rx(n,f);n.write(0x40,6);n.poll(0x10,0x130,0);require(n.read(0x28)==1 && n.read(0x24)==bad+1,"reset preserves overflow diagnostics");
        n.write(0x44,1);payload(n,f);frame(n,f);n.poll(0x10,16,16);require(n.read(0x110)>0,"live wide capture");rx(n,f,false);
        Sim operator_sim; auto operator_clock=Bus{operator_sim,operator_sim.top.c_awaddr,operator_sim.top.c_awvalid,operator_sim.top.c_awready,operator_sim.top.c_wdata,operator_sim.top.c_wstrb,operator_sim.top.c_wvalid,operator_sim.top.c_wready,operator_sim.top.c_bresp,operator_sim.top.c_bvalid,operator_sim.top.c_bready,operator_sim.top.c_araddr,operator_sim.top.c_arvalid,operator_sim.top.c_arready,operator_sim.top.c_rdata,operator_sim.top.c_rresp,operator_sim.top.c_rvalid,operator_sim.top.c_rready};
        auto operator_network=Bus{operator_sim,operator_sim.top.n_awaddr,operator_sim.top.n_awvalid,operator_sim.top.n_awready,operator_sim.top.n_wdata,operator_sim.top.n_wstrb,operator_sim.top.n_wvalid,operator_sim.top.n_wready,operator_sim.top.n_bresp,operator_sim.top.n_bvalid,operator_sim.top.n_bready,operator_sim.top.n_araddr,operator_sim.top.n_arvalid,operator_sim.top.n_arready,operator_sim.top.n_rdata,operator_sim.top.n_rresp,operator_sim.top.n_rvalid,operator_sim.top.n_rready};
        tunnel_bench_run({&operator_clock,client_read,client_write},{&operator_network,client_read,client_write});
        std::cout<<"{\"passed\":true,\"cycles\":"<<cycles<<",\"axi_writes\":"<<writes<<",\"axi_reads\":"<<reads<<",\"held_response_checks\":"<<held<<",\"checks\":"<<checks<<",\"fixture_frames\":"<<BENCH_FIXTURE_COUNT<<"}\n";
    } catch(const std::exception &e) {std::cerr<<"FAIL "<<e.what()<<" cycle="<<cycles<<'\n';return 1;}
}
