// Zero-delay behavioral models of the 7-series primitives used by fpga/mac,
// for Verilator only. They model clock-edge behavior, not I/O timing:
// IDELAYE2 adds no delay and BUFIO/BUFR add no insertion delay here.
// Vivado timing analysis (vivado/) covers the real I/O delays.
/* verilator lint_off DECLFILENAME */
/* verilator lint_off UNUSEDPARAM */
/* verilator lint_off UNUSEDSIGNAL */
module IDDR #(
    parameter DDR_CLK_EDGE = "SAME_EDGE_PIPELINED",
    parameter INIT_Q1 = 1'b0,
    parameter INIT_Q2 = 1'b0,
    parameter SRTYPE = "SYNC"
) (
    output reg Q1, Q2,
    input wire C, CE, D, R, S
);
    reg rise_sample, fall_sample;
    initial begin
        if (DDR_CLK_EDGE != "SAME_EDGE_PIPELINED") $fatal(1, "model supports SAME_EDGE_PIPELINED only");
        Q1 = INIT_Q1; Q2 = INIT_Q2; rise_sample = 0; fall_sample = 0;
    end
    always @(posedge C) begin
        rise_sample <= D;
        Q1 <= rise_sample;
        Q2 <= fall_sample;
    end
    always @(negedge C) fall_sample <= D;
endmodule

module ODDR #(
    parameter DDR_CLK_EDGE = "SAME_EDGE",
    parameter INIT = 1'b0,
    parameter SRTYPE = "SYNC"
) (
    output wire Q,
    input wire C, CE, D1, D2, R, S
);
    reg first, second;
    initial begin
        if (DDR_CLK_EDGE != "SAME_EDGE") $fatal(1, "model supports SAME_EDGE only");
        first = INIT; second = INIT;
    end
    always @(posedge C) begin
        first <= D1;
        second <= D2;
    end
    assign Q = C ? first : second;
endmodule

module BUFIO (output wire O, input wire I);
    assign O = I;
endmodule

module BUFR #(
    parameter BUFR_DIVIDE = "BYPASS",
    parameter SIM_DEVICE = "7SERIES"
) (
    output wire O,
    input wire CE, CLR, I
);
    initial if (BUFR_DIVIDE != "BYPASS") $fatal(1, "model supports BYPASS only");
    assign O = I;
endmodule

module IDELAYE2 #(
    parameter IDELAY_TYPE = "FIXED",
    parameter integer IDELAY_VALUE = 0,
    parameter DELAY_SRC = "IDATAIN",
    parameter HIGH_PERFORMANCE_MODE = "TRUE",
    parameter SIGNAL_PATTERN = "DATA",
    parameter real REFCLK_FREQUENCY = 200.0,
    parameter CINVCTRL_SEL = "FALSE",
    parameter PIPE_SEL = "FALSE"
) (
    output wire DATAOUT,
    output wire [4:0] CNTVALUEOUT,
    input wire IDATAIN, DATAIN, C, CE, INC, LD, LDPIPEEN, REGRST, CINVCTRL,
    input wire [4:0] CNTVALUEIN
);
    assign DATAOUT = IDATAIN;
    assign CNTVALUEOUT = 5'(IDELAY_VALUE);
endmodule
/* verilator lint_on UNUSEDSIGNAL */
/* verilator lint_on UNUSEDPARAM */
/* verilator lint_on DECLFILENAME */
