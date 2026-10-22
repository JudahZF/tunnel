// RX clock domain. Removes the preamble and SFD from registered GMII and
// writes entries into the clock-crossing FIFO. Entry = {end, error, data}.
// Data entry: one frame byte (the first is destination MAC byte 0) and RX_ER.
// End entry: closes a frame. data[0] = preamble error (RX_DV without a clean
// 0x55..0xd5 start; no data entries were written), data[1] = bytes lost
// because the FIFO was full. Any number of 0x55 bytes may precede 0xd5.
// The preamble writes nothing, so the FIFO is empty when byte 0 is written
// after an inter-frame gap; this makes the byte-0 crossing latency depend
// only on clock phase (see tunnel_mac_cdc_fifo and ../README.md).
module tunnel_mac_rx_front (
    input wire rx_clk, rx_rst,
    input wire [7:0] gmii_rxd,
    input wire gmii_rx_dv, gmii_rx_er,
    input wire [4:0] wfree,
    output reg write,
    output reg [9:0] wdata
);
    localparam [1:0] IDLE = 2'd0, PREAMBLE = 2'd1, DATA = 2'd2, DISCARD = 2'd3;
    reg [1:0] state;
    reg lost;
    wire clean_preamble = !gmii_rx_er && gmii_rxd == 8'h55;
    wire clean_sfd = !gmii_rx_er && gmii_rxd == 8'hd5;

    always @* begin
        write = 0;
        wdata = 0;
        if (state == DATA) begin
            if (gmii_rx_dv) begin
                write = wfree >= 5'd2; // Keep one slot for the end entry.
                wdata = {1'b0, gmii_rx_er, gmii_rxd};
            end else begin
                write = wfree != 0;
                wdata = {2'b10, 6'd0, lost, 1'b0};
            end
        end else if ((state == PREAMBLE || state == DISCARD) && !gmii_rx_dv) begin
            write = wfree != 0;
            wdata = {2'b10, 6'd0, 1'b0, 1'b1};
        end
    end

    always @(posedge rx_clk or posedge rx_rst) begin
        if (rx_rst) begin
            state <= IDLE;
            lost <= 0;
        end else begin
            case (state)
                IDLE: if (gmii_rx_dv) state <= clean_sfd ? DATA : (clean_preamble ? PREAMBLE : DISCARD);
                PREAMBLE: if (!gmii_rx_dv) state <= IDLE;
                          else if (clean_sfd) state <= DATA;
                          else if (!clean_preamble) state <= DISCARD;
                DATA: begin
                    if (gmii_rx_dv && !write) lost <= 1;
                    if (!gmii_rx_dv) begin
                        state <= IDLE;
                        lost <= 0;
                    end
                end
                default: if (!gmii_rx_dv) state <= IDLE;
            endcase
        end
    end
endmodule
