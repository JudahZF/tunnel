// One pulse per PTP second from tunnel_disciplined_clock, for latency
// calibration (fpga/mac/CALIBRATION.md). Same clk; synchronous rst.
//
// Rule, per reference cycle k with clock reading T_k (seconds, nanoseconds,
// fraction):
// - Cycle k is a second boundary when T_k.seconds != T_(k-1).seconds and
//   clock_step is low in cycle k: the clock ticked into a new second. A
//   seed or step is not a boundary.
// - pps is a register. At the end of cycle k it becomes 0 when enable or
//   time_valid is low or clock_step is high in cycle k; else 1 at a second
//   boundary; else 0 when T_k.nanoseconds >= width_ns; else it holds.
// - So pps rises at the edge that starts cycle k + 1, and that edge's own
//   reading T_(k+1) is the local PTP time of the rising edge: 1 to 2
//   increments after the second (8 to 16 ns at 125 MHz nominal). The module
//   latches T_(k+1) as the edge record and counts the edge, one cycle after
//   the rise. The falling edge is likewise 1 to 2 increments after
//   second + width_ns; a width below 2 increments gives a one-cycle pulse.
// width_ns must be 1..999,999,999; the PS bridge refuses other values.
module tunnel_clock_pps (
    input wire clk, rst,
    input wire enable,
    input wire [29:0] width_ns,
    input wire [47:0] seconds,
    input wire [31:0] nanoseconds, fraction,
    input wire time_valid, clock_step,
    output reg pps,
    output reg [31:0] edge_count,
    output reg [47:0] edge_seconds,
    output reg [31:0] edge_nanoseconds, edge_fraction
);
    reg [47:0] last_seconds;
    reg rose;
    wire boundary = seconds != last_seconds && !clock_step;
    always @(posedge clk) begin
        if (rst) begin
            pps <= 0;
            rose <= 0;
            last_seconds <= 0;
            edge_count <= 0;
            edge_seconds <= 0;
            edge_nanoseconds <= 0;
            edge_fraction <= 0;
        end else begin
            last_seconds <= seconds;
            rose <= 0;
            if (!enable || !time_valid || clock_step) pps <= 0;
            else if (boundary) begin
                pps <= 1;
                rose <= 1;
            end else if (nanoseconds >= {2'b0, width_ns}) pps <= 0;
            if (rose) begin
                edge_count <= edge_count + 1'b1;
                edge_seconds <= seconds;
                edge_nanoseconds <= nanoseconds;
                edge_fraction <= fraction;
            end
        end
    end
endmodule
