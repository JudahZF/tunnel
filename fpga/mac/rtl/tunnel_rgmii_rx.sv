// RGMII receive I/O for 7-series HR banks at 1000 Mb/s.
// RXC enters a clock-capable pin. BUFIO clocks the IDDRs; BUFR (no divide)
// clocks the fabric in the same clock region. Both follow any RXC frequency
// without lock, so a PHY that changes or stops RXC needs no MMCM recovery.
// USE_IDELAY=1 adds fixed IDELAYE2 elements: RXC_DELAY_TAPS on RXC before
// BUFIO/BUFR, and RXD_DELAY_TAPS on RXD/RX_CTL (one tap is 78.125 ps with a
// 200 MHz IDELAYCTRL reference). The integration then needs an IDELAYCTRL in
// IODELAY_GROUP. The clock delay moves the capture edge into the data eye of
// an edge-aligned PHY (no PHY RX delay); see ../vivado/ for the tap choice.
// IDDR SAME_EDGE_PIPELINED presents the rising (low nibble) and falling (high
// nibble) samples together on the next rising edge. GMII outputs are
// registered on rx_clk. RX_ER = RX_CTL(rise) ^ RX_CTL(fall).
module tunnel_rgmii_rx #(
    parameter integer USE_IDELAY = 1,
    parameter integer RXC_DELAY_TAPS = 6,
    parameter integer RXD_DELAY_TAPS = 0,
    // Used only by the IODELAY_GROUP attribute below.
    /* verilator lint_off UNUSEDPARAM */
    parameter IODELAY_GROUP = "tunnel_rgmii"
    /* verilator lint_on UNUSEDPARAM */
) (
    input wire rgmii_rxc,
    input wire [3:0] rgmii_rxd,
    input wire rgmii_rx_ctl,
    output wire rx_clk,
    output reg [7:0] gmii_rxd,
    output reg gmii_rx_dv, gmii_rx_er
);
    generate
        if (USE_IDELAY < 0 || USE_IDELAY > 1 || RXC_DELAY_TAPS < 0 || RXC_DELAY_TAPS > 31 ||
            RXD_DELAY_TAPS < 0 || RXD_DELAY_TAPS > 31) begin : bad_parameters
            TUNNEL_RGMII_RX_UNSUPPORTED_PARAMETERS invalid_parameters();
        end
    endgenerate
    wire io_clk, rxc_delayed;
    /* verilator lint_off UNUSEDSIGNAL */
    wire [29:0] delay_taps; // Fixed taps; read back only for debug.
    /* verilator lint_on UNUSEDSIGNAL */
    if (USE_IDELAY != 0) begin : clock_delay
        (* IODELAY_GROUP = IODELAY_GROUP *)
        IDELAYE2 #(
            .IDELAY_TYPE("FIXED"), .IDELAY_VALUE(RXC_DELAY_TAPS), .DELAY_SRC("IDATAIN"),
            .HIGH_PERFORMANCE_MODE("TRUE"), .SIGNAL_PATTERN("CLOCK"),
            .REFCLK_FREQUENCY(200.0), .CINVCTRL_SEL("FALSE"), .PIPE_SEL("FALSE")
        ) element (
            .IDATAIN(rgmii_rxc), .DATAOUT(rxc_delayed), .DATAIN(1'b0), .C(1'b0), .CE(1'b0),
            .INC(1'b0), .LD(1'b0), .LDPIPEEN(1'b0), .REGRST(1'b0), .CINVCTRL(1'b0),
            .CNTVALUEIN(5'd0), .CNTVALUEOUT(delay_taps[29:25])
        );
    end else begin : clock_direct
        assign rxc_delayed = rgmii_rxc;
        assign delay_taps[29:25] = 0;
    end
    BUFIO rxc_io (.I(rxc_delayed), .O(io_clk));
    BUFR #(.BUFR_DIVIDE("BYPASS"), .SIM_DEVICE("7SERIES")) rxc_region (
        .I(rxc_delayed), .CE(1'b1), .CLR(1'b0), .O(rx_clk)
    );

    wire [4:0] pins = {rgmii_rx_ctl, rgmii_rxd};
    wire [4:0] delayed, rise, fall;
    genvar i;
    for (i = 0; i < 5; i = i + 1) begin : lane
        if (USE_IDELAY != 0) begin : delay
            (* IODELAY_GROUP = IODELAY_GROUP *)
            IDELAYE2 #(
                .IDELAY_TYPE("FIXED"), .IDELAY_VALUE(RXD_DELAY_TAPS), .DELAY_SRC("IDATAIN"),
                .HIGH_PERFORMANCE_MODE("TRUE"), .SIGNAL_PATTERN("DATA"),
                .REFCLK_FREQUENCY(200.0), .CINVCTRL_SEL("FALSE"), .PIPE_SEL("FALSE")
            ) element (
                .IDATAIN(pins[i]), .DATAOUT(delayed[i]), .DATAIN(1'b0), .C(1'b0), .CE(1'b0),
                .INC(1'b0), .LD(1'b0), .LDPIPEEN(1'b0), .REGRST(1'b0), .CINVCTRL(1'b0),
                .CNTVALUEIN(5'd0), .CNTVALUEOUT(delay_taps[5*i +: 5])
            );
        end else begin : direct
            assign delayed[i] = pins[i];
            assign delay_taps[5*i +: 5] = 0;
        end
        IDDR #(.DDR_CLK_EDGE("SAME_EDGE_PIPELINED"), .INIT_Q1(1'b0), .INIT_Q2(1'b0), .SRTYPE("SYNC")) capture (
            .C(io_clk), .CE(1'b1), .D(delayed[i]), .R(1'b0), .S(1'b0), .Q1(rise[i]), .Q2(fall[i])
        );
    end

    always @(posedge rx_clk) begin
        gmii_rxd <= {fall[3:0], rise[3:0]};
        gmii_rx_dv <= rise[4];
        gmii_rx_er <= rise[4] ^ fall[4];
    end
endmodule
