#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#if __BYTE_ORDER__ != __ORDER_LITTLE_ENDIAN__
#error "The UIO test client requires a little-endian PS host"
#endif

enum {
    SIGNATURE=0x000, ABI=0x004, CAPS=0x008, STATUS=0x00c, RESET=0x010,
    CHANNELS=0x018, PACKET_SAMPLES=0x01c, LATENCY=0x020, RATE=0x024,
    TIME_STAGE=0x030, TIME_COMMIT=0x038, CFG_FLOW=0x040, CFG_GEN=0x044,
    CFG_ACTIVATE=0x048, CFG_PUSH=0x050, RX_ARRIVAL=0x060, RX_META=0x068,
    RX_PUSH=0x06c, PRESENT_STAGE=0x070, PRESENT_PUSH=0x078,
    SOURCE_DATA=0x080, SOURCE_META=0x084, SOURCE_TIME=0x088, SOURCE_PUSH=0x090,
    CAPTURE_DATA=0x0a0, CAPTURE_META=0x0a4, CAPTURE_TIME=0x0a8, CAPTURE_POP=0x0b0,
    TX_HEAD=0x0b8, TX_POP=0x0bc, SNAPSHOT=0x0c0, SNAPSHOT_SEQ=0x0c4,
    COUNTERS=0x100, REGISTER_BYTES=0x130
};
static volatile uint32_t *registers;
static uint64_t timeout_ns = UINT64_C(1000000000);
static void fail(const char *message) { fprintf(stderr,"FAIL: %s\n",message); exit(EXIT_FAILURE); }
static void os_fail(const char *message) { perror(message); exit(EXIT_FAILURE); }
static void io_barrier(void) {
    atomic_signal_fence(memory_order_seq_cst);
#if defined(__arm__) || defined(__aarch64__)
    __asm__ __volatile__("dmb sy" ::: "memory");
#else
    atomic_thread_fence(memory_order_seq_cst);
#endif
}
static uint32_t rd(unsigned address) {
    io_barrier(); uint32_t value=registers[address/4]; io_barrier(); return value;
}
static void wr(unsigned address,uint32_t value) {
    io_barrier(); registers[address/4]=value; io_barrier();
    (void)rd(STATUS); // Serialize posted writes through the same AXI slave.
}
static uint64_t monotonic_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC,&ts)!=0) os_fail("clock_gettime");
    return (uint64_t)ts.tv_sec*UINT64_C(1000000000)+(uint64_t)ts.tv_nsec;
}
static void wait_status(uint32_t mask,uint32_t value) {
    uint64_t start=monotonic_ns();
    while ((rd(STATUS)&mask)!=value) {
        if (monotonic_ns()-start>=timeout_ns) {
            fprintf(stderr,"FAIL: timeout mask=0x%08" PRIx32 " wanted=0x%08" PRIx32
                    " status=0x%08" PRIx32 "\n",mask,value,rd(STATUS));
            exit(EXIT_FAILURE);
        }
        struct timespec pause={.tv_sec=0,.tv_nsec=10000};
        while (nanosleep(&pause,&pause)!=0) if (errno!=EINTR) os_fail("nanosleep");
    }
}
static void stage64(unsigned address,uint64_t value) { wr(address,(uint32_t)value); wr(address+4,(uint32_t)(value>>32)); }
static uint64_t read64(unsigned address) { uint32_t lo=rd(address); return ((uint64_t)rd(address+4)<<32)|lo; }
static void timeline(uint64_t now,bool valid) { stage64(TIME_STAGE,now); wr(TIME_COMMIT,valid?1:0); }
static void read_sysfs(const char *device,const char *suffix,char *out,size_t capacity) {
    char path[256];
    int n=snprintf(path,sizeof(path),"/sys/class/uio/%s/%s",device,suffix);
    if (n<0 || (size_t)n>=sizeof(path)) fail("sysfs path too long");
    FILE *file=fopen(path,"r"); if (!file) os_fail(path);
    if (!fgets(out,(int)capacity,file)) fail("empty sysfs attribute");
    if (!strchr(out,'\n') && !feof(file)) fail("sysfs attribute too long");
    if (fclose(file)!=0) os_fail("fclose sysfs");
    out[strcspn(out,"\r\n")]='\0'; if (!*out) fail("empty sysfs attribute");
}
static uint64_t parse_number(const char *text) {
    if (*text=='-' || *text=='+') fail("invalid unsigned number");
    char *end=NULL; errno=0; unsigned long long value=strtoull(text,&end,0);
    if (errno || !*text || *end) fail("invalid unsigned number");
    return (uint64_t)value;
}
static uint64_t sysfs_number(const char *device,const char *suffix) {
    char text[128]; read_sysfs(device,suffix,text,sizeof(text)); return parse_number(text);
}
static void send_packet(const uint8_t *packet,size_t length,bool frame_ok) {
    stage64(RX_ARRIVAL,0); wr(RX_META,frame_ok?2:0);
    for (size_t i=0;i<length;++i) {
        wait_status(2,0); wr(RX_PUSH,packet[i]|(i+1==length?256u:0u));
    }
    wait_status(2,0);
}
static void check_equal(uint64_t got,uint64_t expected,const char *field) {
    if (got!=expected) {
        fprintf(stderr,"FAIL: %s got=0x%016" PRIx64 " expected=0x%016" PRIx64 "\n",field,got,expected);
        exit(EXIT_FAILURE);
    }
}
static void snapshot(uint32_t values[12]) {
    uint32_t previous=rd(SNAPSHOT_SEQ); wr(SNAPSHOT,1);
    check_equal(rd(SNAPSHOT_SEQ),previous+1u,"snapshot sequence");
    for (unsigned i=0;i<12;++i) values[i]=rd(COUNTERS+4*i);
}
static void test_roundtrip(void) {
    static const int32_t samples[6]={0x123456,-0x123456,1,-1,0x7fffff,-0x800000};
    uint8_t packet[34]={0,0,0,7,0,0,0,42,0,0,0,0,0,0,0,0};
    for (unsigned i=0;i<6;++i) {
        uint32_t value=(uint32_t)samples[i];
        packet[16+3*i]=(uint8_t)(value>>16); packet[17+3*i]=(uint8_t)(value>>8); packet[18+3*i]=(uint8_t)value;
    }
    wr(RESET,1); timeline(0,true);
    wr(CFG_FLOW,42); wr(CFG_GEN,7); stage64(CFG_ACTIVATE,0);
    wait_status(1,0); wr(CFG_PUSH,1); wait_status(1,0);
    if (rd(STATUS)&128) fail("core rejected configuration");
    send_packet(packet,sizeof(packet),true);
    send_packet(packet,sizeof(packet),true);
    send_packet(packet,sizeof(packet),false);
    for (uint64_t frame=0;frame<3;++frame) {
        timeline(((16+frame)*31250+2)/3,true);
        wait_status(4,0); stage64(PRESENT_STAGE,16+frame); wr(PRESENT_PUSH,1);
        for (uint32_t channel=0;channel<2;++channel) {
            wait_status(16,16);
            uint32_t data=rd(CAPTURE_DATA),meta=rd(CAPTURE_META);
            uint64_t time=read64(CAPTURE_TIME);
            check_equal(data,(uint32_t)samples[frame*2+channel],"capture sample");
            check_equal(meta,channel|(channel==1?65536u:0u),"capture metadata");
            check_equal(time,16+frame,"capture presentation time");
            wait_status(8,0); wr(SOURCE_DATA,data&0xffffff); wr(SOURCE_META,meta);
            stage64(SOURCE_TIME,time-16); wr(SOURCE_PUSH,1); wr(CAPTURE_POP,1);
        }
    }
    for (size_t i=0;i<sizeof(packet);++i) {
        wait_status(32,32);
        check_equal(rd(TX_HEAD),packet[i]|(i+1==sizeof(packet)?256u:0u),"TX byte/last");
        wr(TX_POP,1);
    }
    wait_status(8,0);
    uint32_t values[12]; snapshot(values);
    const uint32_t expected[12]={1,1,0,0,1,0,0,0,0,0,0,1};
    static const char *const names[12]={"received","duplicate","late","lost","invalid","unknown_flow",
        "wrong_generation","path_mismatch","tx_error","axi_write_error","cfg_error","cfg_complete"};
    for (unsigned i=0;i<12;++i) {
        printf("%s=%" PRIu32 "\n",names[i],values[i]); check_equal(values[i],expected[i],names[i]);
    }
    if (rd(STATUS)&32) fail("unexpected extra TX byte");
    // Leave media disabled and queues flushed after the deterministic test.
    wr(RESET,1);
    puts("PASS: RX/capture/source/TX deterministic 34-byte packet and counters");
}
static void validate_registers(void) {
    check_equal(rd(SIGNATURE),0x544d4531,"capability signature");
    check_equal(rd(ABI),0x10000,"ABI"); check_equal(rd(CAPS),31,"capabilities");
    check_equal(rd(CHANNELS),2,"channels"); check_equal(rd(PACKET_SAMPLES),3,"packet samples");
    check_equal(rd(LATENCY),16,"latency"); check_equal(rd(RATE),96000,"rate");
}
static void usage(const char *program) {
    fprintf(stderr,"usage: %s /dev/uioX --uio-name NAME --map-name NAME [--timeout-ms N] [--probe-only]\n",program);
    exit(EXIT_FAILURE);
}
int main(int argc,char **argv) {
    if (argc<6) usage(argv[0]);
    const char *path=argv[1],*uio_name=NULL,*map_name=NULL; bool probe=false;
    if (strncmp(path,"/dev/uio",8)!=0 || !path[8]) fail("pass an explicit /dev/uioX device");
    for (const char *p=path+8;*p;++p) if (*p<'0'||*p>'9') fail("invalid /dev/uioX path");
    for (int i=2;i<argc;++i) {
        if (!strcmp(argv[i],"--probe-only")) probe=true;
        else if (i+1<argc && !strcmp(argv[i],"--uio-name")) uio_name=argv[++i];
        else if (i+1<argc && !strcmp(argv[i],"--map-name")) map_name=argv[++i];
        else if (i+1<argc && !strcmp(argv[i],"--timeout-ms")) {
            uint64_t ms=parse_number(argv[++i]); if (ms<1 || ms>60000) fail("timeout-ms must be 1..60000");
            timeout_ns=ms*UINT64_C(1000000);
        } else usage(argv[0]);
    }
    if (!uio_name || !*uio_name || !map_name || !*map_name) usage(argv[0]);
    const char *device=path+5; char actual[256];
    read_sysfs(device,"name",actual,sizeof(actual)); if (strcmp(actual,uio_name)) fail("UIO name mismatch");
    read_sysfs(device,"maps/map0/name",actual,sizeof(actual)); if (strcmp(actual,map_name)) fail("map0 name mismatch");
    uint64_t map_size=sysfs_number(device,"maps/map0/size"),offset=sysfs_number(device,"maps/map0/offset");
    long page_size=sysconf(_SC_PAGESIZE);
    if (page_size<=0 || map_size<REGISTER_BYTES || map_size>UINT64_C(16777216) ||
        offset!=0) fail("map0 must cover the registers and have a zero page offset");
    size_t length=(size_t)map_size;
    int fd=open(path,(probe?O_RDONLY:O_RDWR)|O_SYNC|O_CLOEXEC); if (fd<0) os_fail(path);
    void *mapping=mmap(NULL,length,PROT_READ|(probe?0:PROT_WRITE),MAP_SHARED,fd,0);
    if (mapping==MAP_FAILED) os_fail("mmap UIO map0");
    registers=(volatile uint32_t *)((uint8_t *)mapping+(size_t)offset);
    validate_registers();
    printf("Validated %s name=%s map0=%s size=%" PRIu64 " offset=%" PRIu64 " ABI=1.0\n",path,uio_name,map_name,map_size,offset);
    if (!probe) test_roundtrip();
    if (munmap(mapping,length)!=0) os_fail("munmap");
    if (close(fd)!=0) os_fail("close");
    return EXIT_SUCCESS;
}
