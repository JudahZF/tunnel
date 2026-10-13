// RGMII transmit I/O for 7-series HR banks at 1000 Mb/s.
// ODDR SAME_EDGE: the byte registered at a clk rising edge leaves as the low
// nibble on the next rising edge and the high nibble on the following falling
// edge. TX_CTL carries TX_EN (rise) and TX_EN ^ TX_ER (fall).
// TXC is forwarded by an ODDR on txc_clk: a 90 degree copy of clk for a PHY
// without TX internal delay (TXC_SHIFT_NS=2 in tunnel_mac), or clk itself for
// a PHY with TX internal delay enabled (TXC_SHIFT_NS=0).
module tunnel_rgmii_tx (
    input wire clk, txc_clk,
    input wire [7:0] gmii_txd,
    input wire gmii_tx_en, gmii_tx_er,
    output wire rgmii_txc,
    output wire [3:0] rgmii_txd,
    output wire rgmii_tx_ctl
);
    wire [4:0] rise = {gmii_tx_en, gmii_txd[3:0]};
    wire [4:0] fall = {gmii_tx_en ^ gmii_tx_er, gmii_txd[7:4]};
    wire [4:0] pins;
    genvar i;
    for (i = 0; i < 5; i = i + 1) begin : lane
        ODDR #(.DDR_CLK_EDGE("SAME_EDGE"), .INIT(1'b0), .SRTYPE("SYNC")) launch (
            .C(clk), .CE(1'b1), .D1(rise[i]), .D2(fall[i]), .R(1'b0), .S(1'b0), .Q(pins[i])
        );
    end
    assign {rgmii_tx_ctl, rgmii_txd} = pins;
    ODDR #(.DDR_CLK_EDGE("SAME_EDGE"), .INIT(1'b0), .SRTYPE("SYNC")) forward (
        .C(txc_clk), .CE(1'b1), .D1(1'b1), .D2(1'b0), .R(1'b0), .S(1'b0), .Q(rgmii_txc)
    );
endmodule
