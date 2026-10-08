// Focused refusal test. The MMIO backing is ordinary RAM; no device is opened.
#define main uio_client_main
#include "../client/tunnel_uio_test.c"
#undef main
#include <sys/wait.h>

static uint32_t fake_registers[1024];
static void expect_validation(unsigned address,uint32_t value,bool success) {
    uint32_t saved=fake_registers[address/4]; fake_registers[address/4]=value;
    pid_t child=fork(); if (child<0) os_fail("fork");
    if (child==0) { validate_registers(); _exit(EXIT_SUCCESS); }
    int status=0;
    if (waitpid(child,&status,0)!=child) os_fail("waitpid");
    if (!WIFEXITED(status) || WEXITSTATUS(status)!=(success?EXIT_SUCCESS:EXIT_FAILURE))
        fail("client hardware validation did not reject the expected signature/ABI/capability/shape");
    fake_registers[address/4]=saved;
}
int main(void) {
    fake_registers[SIGNATURE/4]=0x544d4531; fake_registers[ABI/4]=0x10000;
    fake_registers[CAPS/4]=31; fake_registers[CHANNELS/4]=2;
    fake_registers[PACKET_SAMPLES/4]=3; fake_registers[LATENCY/4]=16;
    fake_registers[RATE/4]=96000;
    registers=fake_registers;
    expect_validation(SIGNATURE,0x544d4531,true);
    expect_validation(SIGNATURE,0,false);
    expect_validation(ABI,0x20000,false);
    expect_validation(CAPS,0,false);
    expect_validation(CHANNELS,128,false);
    expect_validation(PACKET_SAMPLES,6,false);
    expect_validation(LATENCY,32,false);
    expect_validation(RATE,48000,false);
    puts("PASS UIO client rejects absent signature, incompatible ABI/capabilities and unsupported shape before writes");
    return EXIT_SUCCESS;
}
