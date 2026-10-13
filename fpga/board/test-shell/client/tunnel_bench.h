#ifndef TUNNEL_BENCH_H
#define TUNNEL_BENCH_H
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
struct bench_io {
    void *context;
    uint32_t (*read)(void *context, unsigned offset);
    void (*write)(void *context, unsigned offset, uint32_t value);
};
void tunnel_bench_run(struct bench_io clock, struct bench_io network);
#ifdef __cplusplus
}
#endif
#endif
