#define _POSIX_C_SOURCE 200809L
#include "tunnel_bench.h"
#include "fixtures.h"
#include <errno.h>
#include <inttypes.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#ifndef BENCH_NO_MAIN
#include <fcntl.h>
#include <limits.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>
#include "handoff.h"
#endif

static unsigned comparisons;
static void check(bool pass, const char *message) {
    ++comparisons;
    if (!pass) { fprintf(stderr, "FAIL %s\n", message); exit(1); }
}
static uint64_t monotonic_ns(void) {
    struct timespec now;
    check(clock_gettime(CLOCK_MONOTONIC, &now) == 0, "monotonic clock");
    return (uint64_t)now.tv_sec * UINT64_C(1000000000) + (uint64_t)now.tv_nsec;
}
static uint32_t poll(struct bench_io io, unsigned offset, uint32_t mask, uint32_t expected) {
    const uint64_t end = monotonic_ns() + UINT64_C(2000000000);
    do {
        const uint32_t value = io.read(io.context, offset);
        if ((value & mask) == expected) return value;
    } while (monotonic_ns() < end);
    check(false, "operation timeout (2 seconds)");
    return 0;
}
static void clock_command(struct bench_io io, const uint32_t words[12], unsigned error) {
    (void)poll(io, 0x10, 3, 0);
    for (unsigned i = 0; i < 12; ++i) io.write(io.context, 0x80 + 4*i, words[i]);
    io.write(io.context, 0x40, 1);
    (void)poll(io, 0x10, 2, 2);
    check(io.read(io.context, 0x14) == error, "clock command response");
    io.write(io.context, 0x40, 2);
    (void)poll(io, 0x10, 2, 0);
}
static void clock_snapshot(struct bench_io io, uint32_t words[15]) {
    io.write(io.context, 0x40, 3);
    (void)poll(io, 0x10, 4, 4);
    for (unsigned i = 0; i < 15; ++i) words[i] = io.read(io.context, 0x100 + 4*i);
    for (unsigned i = 0; i < 15; ++i) check(words[i] == io.read(io.context, 0x100 + 4*i), "held clock snapshot");
    io.write(io.context, 0x40, 4);
    (void)poll(io, 0x10, 4, 0);
}
static int64_t snapshot_delta(const uint32_t after[15], const uint32_t before[15]) {
    const uint64_t a = ((uint64_t)after[1] << 32) | after[0];
    const uint64_t b = ((uint64_t)before[1] << 32) | before[0];
    check(a <= (uint64_t)INT64_MAX && b <= (uint64_t)INT64_MAX, "seconds range");
    const int64_t seconds = (int64_t)a - (int64_t)b;
    check(seconds >= -4 && seconds <= 4, "bounded step seconds");
    return seconds * INT64_C(1000000000) + (int64_t)after[2] - (int64_t)before[2];
}
static void step_check(struct bench_io io, uint32_t command[12], int32_t delta) {
    uint32_t before[15], after[15];
    const uint64_t start = monotonic_ns();
    clock_snapshot(io, before);
    command[0] = 1;
    command[4] = (uint32_t)delta;
    command[5] = command[6] = command[7] = delta < 0 ? UINT32_MAX : 0;
    clock_command(io, command, 0);
    clock_snapshot(io, after);
    const uint64_t elapsed = monotonic_ns() - start;
    const int64_t observed = snapshot_delta(after, before);
    check(elapsed < UINT64_C(2000000000), "software read bound");
    check(observed >= (int64_t)delta - INT64_C(1000000) &&
          observed <= (int64_t)delta + (int64_t)elapsed + INT64_C(5000000), "step within software read bound");
    check(after[6] == before[6] + 1 && after[7] == before[7], "step timeline advances once");
}
static uint32_t bits(const uint32_t words[12], unsigned start, unsigned width) {
    const unsigned word = start / 32, shift = start % 32;
    uint64_t value = words[word];
    if (shift + width > 32) value |= (uint64_t)words[word+1] << 32;
    const uint64_t mask = width == 32 ? UINT32_MAX : (UINT64_C(1) << width) - 1;
    return (uint32_t)((value >> shift) & mask);
}
static void captures(struct bench_io io) {
    uint32_t before[15], after[15];
    clock_snapshot(io,before);
    static const uint32_t event[6] = {0x55667788, 0x11223344, 0xabcd, 0x12345, 0x89abcdef, 0x76543210};
    for (unsigned i = 0; i < 6; ++i) io.write(io.context, 0xc0 + 4*i, event[i]);
    io.write(io.context, 0x40, 5);
    io.write(io.context, 0x40, 6);
    (void)poll(io, 0x20, UINT32_MAX, 1);
    (void)poll(io, 0x24, UINT32_MAX, 1);
    clock_snapshot(io,after);
    for (unsigned queue = 0; queue < 2; ++queue) {
        uint32_t head[12];
        const unsigned base = queue ? 0x1c0 : 0x180;
        for (unsigned i = 0; i < 12; ++i) head[i] = io.read(io.context, base + 4*i);
        for (unsigned i = 0; i < 12; ++i) check(head[i] == io.read(io.context, base + 4*i), "held timestamp queue head");
        check(bits(head,198,32) == event[0] && bits(head,230,32) == event[1] && bits(head,262,16) == event[2], "80-bit capture identity");
        check(bits(head,113,32) == event[4] && bits(head,145,32) == event[5], "64-bit capture cookie");
        check(bits(head,197,1) == (event[3]&1) && bits(head,193,4) == ((event[3]>>1)&15) &&
              bits(head,177,16) == ((event[3]>>5)&65535), "capture metadata");
        const uint64_t captured_sec=(uint64_t)bits(head,64,32)|((uint64_t)bits(head,96,16)<<32);
        const uint64_t before_sec=(uint64_t)before[0]|((uint64_t)before[1]<<32);
        const uint64_t after_sec=(uint64_t)after[0]|((uint64_t)after[1]<<32);
        const uint32_t captured_ns=bits(head,32,32);
        check((captured_sec>before_sec || (captured_sec==before_sec && captured_ns>=before[2])) &&
              (captured_sec<after_sec || (captured_sec==after_sec && captured_ns<=after[2])), "capture timestamp within fabric snapshot bounds");
        check(bits(head,310,32)==before[6] && bits(head,342,32)==before[7],"capture timeline");
        check(bits(head,278,32) == 7 && bits(head,112,1) == 1 && bits(head,96,16) == 0x100, "wide capture clock/epoch");
        io.write(io.context, 0x40, queue ? 8 : 7);
        (void)poll(io, queue ? 0x24 : 0x20, UINT32_MAX, 0);
    }
}
static void net_config(struct bench_io io, const struct bench_fixture *f) {
    const uint32_t words[16] = {(uint32_t)f->src_mac, (uint32_t)(f->src_mac>>32),
        (uint32_t)f->dst_mac, (uint32_t)(f->dst_mac>>32), f->src_ip, f->dst_ip,
        (uint32_t)f->src_port | ((uint32_t)f->dst_port<<16),
        (uint32_t)f->dscp | ((uint32_t)f->multicast<<6) | 128u | ((uint32_t)f->tagged<<9) | ((uint32_t)f->path<<10),
        84, f->epoch, 1, 0x200, 0xc0000201, 0xefd4802a, (uint32_t)f->dst_port | 0xf0000u, 84};
    (void)poll(io, 0x10, 1, 0);
    for (unsigned i=0; i<16; ++i) io.write(io.context, 0x80+4*i, words[i]);
    io.write(io.context, 0x40, 1);
    const uint32_t status = poll(io, 0x10, 3, 2);
    check((status & 4) == 0, "network configuration");
    io.write(io.context, 0x40, 2);
}
static void net_payload(struct bench_io io, const struct bench_fixture *f) {
    io.write(io.context, 0xc4, f->id);
    io.write(io.context, 0xc8, 0x12345678);
    io.write(io.context, 0xcc, 0x9abcdef0);
    io.write(io.context, 0xd0, 0x1234);
    const size_t beats = f->payload_bytes ? f->payload_bytes : 1;
    for (size_t i=0; i<beats; ++i) {
        const uint32_t beat = f->payload_bytes ? (uint32_t)f->payload[i] | ((i+1 == beats) ? 256u : 0u) : 768u;
        io.write(io.context, 0xc0, beat);
        io.write(io.context, 0x40, 3);
        (void)poll(io, 0x10, 8, 0);
    }
}
static void net_frame(struct bench_io io, const struct bench_fixture *f) {
    for (size_t i=0; i<f->frame_bytes; ++i) {
        (void)poll(io, 0x10, 32, 32);
        const uint32_t head = io.read(io.context, 0x60);
        check((head&255) == f->frame[i], "independent Ethernet frame byte");
        check(((head&256)!=0) == (i+1 == f->frame_bytes), "Ethernet last");
        check(((head&4096)!=0) == (f->path!=0), "Ethernet path");
        check(io.read(io.context, 0x64) == f->id && io.read(io.context, 0x68) == f->epoch, "Ethernet ID/epoch");
        check(io.read(io.context, 0x70) == 0x12345678 && io.read(io.context, 0x74) == 0x9abcdef0 &&
              io.read(io.context, 0x78) == 0x1234, "Ethernet 80-bit transmit time");
        io.write(io.context, 0x40, 7);
    }
}
static void net_receive(struct bench_io io, const struct bench_fixture *f, bool synthetic) {
    const size_t beats = f->payload_bytes ? f->payload_bytes : 1;
    for (size_t i=0; i<beats; ++i) {
        (void)poll(io, 0x10, 16, 16);
        const uint32_t head = io.read(io.context, 0x100);
        check((head&255) == (f->payload_bytes ? f->payload[i] : 0), "RX payload");
        check(((head&256)!=0) == (i+1 == beats) && (head&512)!=0, "RX validated last");
        check(((head&1024)!=0) == (f->payload_bytes==0), "RX empty event");
        check(((head&2048)!=0) == (f->path!=0) && ((head>>12)&63)==f->dscp, "RX path/DSCP");
        check(io.read(io.context, 0x104)==f->id, "RX packet ID");
        if (synthetic) check(io.read(io.context, 0x108)==0x87654321 && io.read(io.context, 0x10c)==0xfedcba98 &&
                             io.read(io.context, 0x110)==0xabcd, "RX synthetic 80-bit arrival");
        io.write(io.context, 0x40, 4);
    }
}
void tunnel_bench_run(struct bench_io clock, struct bench_io network) {
    comparisons = 0;
    check(clock.read(clock.context,0)==0x54434b31 && network.read(network.context,0)==0x544e4c31, "bench signatures");
    // A fresh bench is required; no test silently resets existing diagnostics.
    check(clock.read(clock.context,0x18)==0 && network.read(network.context,0x14)==0 &&
          network.read(network.context,0x20)==0, "fresh bench required (reboot for a repeat run)");
    uint32_t cmd[12] = {0,0x12345678,0x100,123456789,0,0,0,0,0,0,7,0x1a};
    clock_command(clock,cmd,0);
    uint32_t snap[15];
    clock_snapshot(clock,snap);
    check(snap[1]==0x100 && snap[14]!=0 && snap[5]!=0 && snap[9]==0x1a, "wide seeded clock snapshot");
    captures(clock);
    cmd[0]=2;cmd[8]=100000000;clock_command(clock,cmd,0);
    clock_snapshot(clock,snap);
    check(snap[10]==100000000 && snap[11]==0, "frequency actuator snapshot");
    cmd[8]=(uint32_t)-100000000;cmd[9]=UINT32_MAX;clock_command(clock,cmd,0);
    clock_snapshot(clock,snap);
    check(snap[10]==(uint32_t)-100000000 && snap[11]==UINT32_MAX,"signed frequency snapshot");
    step_check(clock,cmd,1000000000);
    step_check(clock,cmd,-1000000000);
    cmd[0]=3;cmd[11]=0x1d;clock_command(clock,cmd,0);
    cmd[0]=1;clock_command(clock,cmd,2);
    cmd[0]=3;cmd[11]=0x1a;clock_command(clock,cmd,0);
    network.write(network.context,0x44,3);
    network.write(network.context,0xd4,0x87654321);
    network.write(network.context,0xd8,0xfedcba98);
    network.write(network.context,0xdc,0xabcd);
    for (size_t i=0;i<BENCH_FIXTURE_COUNT;++i) {
        const struct bench_fixture *f = &bench_fixtures[i];
        net_config(network,f);net_payload(network,f);net_frame(network,f);net_receive(network,f,true);
    }
    check(network.read(network.context,0x14)==BENCH_FIXTURE_COUNT && network.read(network.context,0x20)==BENCH_FIXTURE_COUNT, "loop counters");
    struct bench_fixture f = bench_fixtures[2];
    f.path=1;
    net_config(network,&f);
    network.write(network.context,0x44,11);net_payload(network,&f);net_frame(network,&f);
    (void)poll(network,0x24,UINT32_MAX,1);check((network.read(network.context,0x48)>>4)==11,"RX rejects corrupted UDP checksum");
    network.write(network.context,0x44,7);net_payload(network,&f);net_frame(network,&f);
    (void)poll(network,0x24,UINT32_MAX,2);check((network.read(network.context,0x48)>>4)==1,"RX rejects synthetic bad FCS");
    network.write(network.context,0x44,3);net_payload(network,&f);net_frame(network,&f);
    (void)poll(network,0x10,16,16);
    const uint32_t rx_head=network.read(network.context,0x100);
    check(rx_head==network.read(network.context,0x100),"held RX head");
    const uint32_t good=network.read(network.context,0x20), bad=network.read(network.context,0x24);
    step_check(clock,cmd,1000);
    (void)poll(network,0x10,0x130,0);
    check(network.read(network.context,0x20)==good && network.read(network.context,0x24)==bad,"step preserves RX diagnostics");
    net_payload(network,&f);net_frame(network,&f);net_receive(network,&f,true);
    network.write(network.context,0x40,6);
    (void)poll(network,0x10,0x130,0);
    check(network.read(network.context,0x20)==good+1 && network.read(network.context,0x24)==bad,"explicit reset preserves RX diagnostics");
    network.write(network.context,0x44,1);net_payload(network,&f);net_frame(network,&f);
    (void)poll(network,0x10,16,16);
    check(network.read(network.context,0x110)!=0,"live 80-bit clock capture");
    net_receive(network,&f,false);
    printf("PASS clock actuator + Ethernet TX/RX logic loopback: %zu fixed Rust frames, %u comparisons; synthetic FCS; no PHY/PTP accuracy claim\n",BENCH_FIXTURE_COUNT,comparisons);
}
#ifndef BENCH_NO_MAIN
struct mapped_device { int fd; volatile uint32_t *words; size_t bytes; };
static uint32_t mmio_read(void *context, unsigned offset) {
    struct mapped_device *device = context;
    check(offset%4==0 && offset<=device->bytes-4,"MMIO read bounds");
    __sync_synchronize();
    const uint32_t value=device->words[offset/4];
    __sync_synchronize();
    return value;
}
static void mmio_write(void *context, unsigned offset, uint32_t value) {
    struct mapped_device *device = context;
    check(offset%4==0 && offset<=device->bytes-4,"MMIO write bounds");
    __sync_synchronize();device->words[offset/4]=value;__sync_synchronize();
}
static void attribute(const char *directory, const char *name, char value[128]) {
    char path[PATH_MAX];
    const int length=snprintf(path,sizeof path,"%s/%s",directory,name);
    check(length>0 && (size_t)length<sizeof path,"attribute path");
    FILE *file=fopen(path,"r");check(file!=NULL,"UIO attribute exists");
    check(fgets(value,128,file)!=NULL,"UIO attribute readable");
    check(fclose(file)==0,"close UIO attribute");
    const size_t end=strcspn(value,"\r\n");value[end]='\0';
}
static uint64_t number(const char *directory,const char *name) {
    char value[128],*end=NULL;attribute(directory,name,value);errno=0;
    const unsigned long long result=strtoull(value,&end,0);
    check(errno==0 && end!=value && *end=='\0',"UIO numeric attribute");
    return (uint64_t)result;
}
static struct mapped_device map_device(const char *path,const char *name,const char *mapname,
                                       uint32_t base,uint32_t signature,bool probe,const char *stub) {
    const char *number_start=strrchr(path,'/');check(number_start!=NULL,"explicit UIO device path");++number_start;
    check(strncmp(number_start,"uio",3)==0 && number_start[3]!='\0',"UIO device basename");
    for (const char *p=number_start+3;*p;++p) check(*p>='0' && *p<='9',"UIO device number");
    if (!stub) check(strncmp(path,"/dev/",5)==0 && strlen(path)==5+strlen(number_start),"explicit /dev/uioN required");
    char directory[PATH_MAX],mapdir[PATH_MAX],value[128];
    const int length=snprintf(directory,sizeof directory,"%s/%s",stub ? stub : "/sys/class/uio",number_start);
    check(length>0 && (size_t)length<sizeof directory,"sysfs path bounds");
    attribute(directory,"name",value);check(strcmp(value,name)==0,"UIO name matches HWH");
    const int mlength=snprintf(mapdir,sizeof mapdir,"%s/maps/map0",directory);
    check(mlength>0 && (size_t)mlength<sizeof mapdir,"map path bounds");
    attribute(mapdir,"name",value);check(strcmp(value,mapname)==0,"map name matches HWH");
    check(number(mapdir,"addr")==base && number(mapdir,"size")==4096 && number(mapdir,"offset")==0,"UIO aperture matches HWH");
    struct mapped_device result={.fd=open(path,(probe ? O_RDONLY : O_RDWR)|O_CLOEXEC),.words=NULL,.bytes=4096};
    check(result.fd>=0,"open explicit UIO device");
    struct stat state;check(fstat(result.fd,&state)==0,"UIO device stat");
    if (stub) check(S_ISREG(state.st_mode) && state.st_size==4096,"RAM validation test stub");
    else {
        check(S_ISCHR(state.st_mode),"UIO character device required");
        attribute(directory,"dev",value);
        char expected[128];
        check(snprintf(expected,sizeof expected,"%u:%u",major(state.st_rdev),minor(state.st_rdev))>0,"UIO identity");
        check(strcmp(value,expected)==0,"UIO device major/minor matches sysfs");
    }
    void *mapping=mmap(NULL,result.bytes,PROT_READ|(probe ? 0 : PROT_WRITE),MAP_SHARED,result.fd,0);
    check(mapping!=MAP_FAILED,"map explicit UIO map0");result.words=mapping;
    check(mmio_read(&result,0)==signature && mmio_read(&result,4)==0x10000 && mmio_read(&result,0xc)==25000000,"signature/ABI/reference clock");
    printf("PROBE %s map0=%s base=0x%08" PRIx32 " bytes=%zu ABI=1.0\n",name,mapname,base,result.bytes);
    return result;
}
int main(int argc,char **argv) {
    const char *clock_path=NULL,*net_path=NULL,*stub=NULL;
    bool probe=false,run=false;
    for (int i=1;i<argc;++i) {
        if (strcmp(argv[i],"--clock")==0 && i+1<argc) clock_path=argv[++i];
        else if (strcmp(argv[i],"--network")==0 && i+1<argc) net_path=argv[++i];
        else if (strcmp(argv[i],"--probe")==0) probe=true;
        else if (strcmp(argv[i],"--run")==0) run=true;
#ifdef BENCH_ALLOW_STUB
        else if (strcmp(argv[i],"--stub-sysfs")==0 && i+1<argc) stub=argv[++i];
#endif
        else {fprintf(stderr,"usage: tunnel-bench --clock /dev/uioN --network /dev/uioM (--probe | --run)\n");return 2;}
    }
    check(clock_path && net_path && probe!=run && strcmp(clock_path,net_path)!=0,"explicit distinct UIO devices and one operation required");
    struct mapped_device clock=map_device(clock_path,CLOCK_UIO_NAME,CLOCK_MAP_NAME,CLOCK_BASE,0x54434b31,probe,stub);
    struct mapped_device net=map_device(net_path,NET_UIO_NAME,NET_MAP_NAME,NET_BASE,0x544e4c31,probe,stub);
    if (run) tunnel_bench_run((struct bench_io){&clock,mmio_read,mmio_write},(struct bench_io){&net,mmio_read,mmio_write});
    check(munmap((void *)clock.words,clock.bytes)==0 && munmap((void *)net.words,net.bytes)==0,"unmap UIO");
    check(close(clock.fd)==0 && close(net.fd)==0,"close UIO");
    return 0;
}
#endif
