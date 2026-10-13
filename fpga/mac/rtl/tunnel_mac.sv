// GMII Ethernet MAC with PTP event timestamps, 1000 Mb/s full duplex only.
// rx_clk: GMII receive clock (PHY recovered). clk: 125 MHz transmit/system
// clock; the PTP time inputs, AXI4-Lite, AXI4-Stream and tunnel_net_* ports
// are synchronous to clk. rst is synchronous to clk and must come from a
// register; it also resets the rx_clk domain asynchronously.
// See ../README.md and ../INTERFACE.md for the register map and contracts.
module tunnel_mac #(
    parameter integer TS_DEPTH = 16,
    parameter integer PS_RX_BYTES = 4096,
    parameter integer PS_TX_BYTES = 4096,
    parameter integer TXC_SHIFT_NS = 2
) (
    input wire clk, rst,
    input wire rx_clk,
    input wire [7:0] gmii_rxd,
    input wire gmii_rx_dv, gmii_rx_er,
    output wire [7:0] gmii_txd,
    output wire gmii_tx_en, gmii_tx_er,

    // PTP timeline from tunnel_disciplined_clock (pre-edge reading convention).
    input wire [47:0] ptp_seconds,
    input wire [31:0] ptp_nanoseconds, ptp_fraction, ptp_epoch,
    input wire [79:0] ptp_now_ns,
    input wire ptp_time_valid, ptp_flush,
    input wire [63:0] ptp_timeline,

    input wire [11:0] s_axi_awaddr,
    input wire s_axi_awvalid,
    output wire s_axi_awready,
    input wire [31:0] s_axi_wdata,
    input wire [3:0] s_axi_wstrb,
    input wire s_axi_wvalid,
    output wire s_axi_wready,
    output reg [1:0] s_axi_bresp,
    output reg s_axi_bvalid,
    input wire s_axi_bready,
    input wire [11:0] s_axi_araddr,
    input wire s_axi_arvalid,
    output wire s_axi_arready,
    output reg [31:0] s_axi_rdata,
    output reg [1:0] s_axi_rresp,
    output reg s_axi_rvalid,
    input wire s_axi_rready,

    output wire m_axis_rx_tvalid,
    input wire m_axis_rx_tready,
    output wire [7:0] m_axis_rx_tdata,
    output wire m_axis_rx_tlast,
    input wire s_axis_tx_tvalid,
    output wire s_axis_tx_tready,
    input wire [7:0] s_axis_tx_tdata,
    input wire s_axis_tx_tlast,

    // To tunnel_net_rx mac_* inputs.
    output wire media_rx_valid,
    input wire media_rx_ready,
    output wire [7:0] media_rx_data,
    output wire media_rx_last, media_rx_frame_ok, media_rx_path,
    output wire [79:0] media_rx_arrival_ns,
    output wire [31:0] media_rx_packet_id,
    // From tunnel_net_tx mac_* outputs.
    input wire media_tx_valid,
    output wire media_tx_ready,
    input wire [7:0] media_tx_data,
    input wire media_tx_last, media_tx_abort,

    output wire irq
);
    localparam integer RX_PIPELINE_NS = 52;
    localparam integer TX_PIPELINE_NS = 8 + TXC_SHIFT_NS;
    localparam [1:0] OKAY = 2'b00, SLVERR = 2'b10;
    generate
        if (TS_DEPTH < 1 || TS_DEPTH > 255 || TXC_SHIFT_NS < 0 || TXC_SHIFT_NS > 7) begin : bad_parameters
            TUNNEL_MAC_UNSUPPORTED_PARAMETERS invalid_parameters();
        end
    endgenerate

    // ---- Receive clock domain and crossing ----
    // rx_rst asserts asynchronously (RXC may be stopped) and releases on
    // the second rx_clk edge after the registered request clears.
    reg rx_reset_request;
    (* ASYNC_REG = "TRUE" *) reg rx_reset_meta, rx_rst;
    always @(posedge clk) rx_reset_request <= rst;
    always @(posedge rx_clk or posedge rx_reset_request) begin
        if (rx_reset_request) begin
            rx_reset_meta <= 1;
            rx_rst <= 1;
        end else begin
            rx_reset_meta <= 0;
            rx_rst <= rx_reset_meta;
        end
    end
    wire [4:0] cdc_free;
    wire cdc_write, entry_valid;
    wire [9:0] cdc_data, entry;
    tunnel_mac_rx_front front (
        .rx_clk(rx_clk), .rx_rst(rx_rst), .gmii_rxd(gmii_rxd), .gmii_rx_dv(gmii_rx_dv),
        .gmii_rx_er(gmii_rx_er), .wfree(cdc_free), .write(cdc_write), .wdata(cdc_data)
    );
    tunnel_mac_cdc_fifo #(.WIDTH(10), .ADDR_BITS(4)) crossing (
        .wclk(rx_clk), .wrst(rx_rst), .write(cdc_write), .wdata(cdc_data), .wfree(cdc_free),
        .rclk(clk), .rrst(rst), .rvalid(entry_valid), .rdata(entry)
    );

    // ---- Configuration ----
    reg rx_enable, tx_enable, media_enable, rx_ts_enable, tx_ts_enable, path, irq_enable;
    reg [15:0] media_port, rx_latency_ns, tx_latency_ns;

    wire rx_event_valid, tx_event_valid;
    wire [373:0] rx_event_record, tx_event_record;
    wire [31:0] rx_good, rx_fcs, rx_phy, rx_runt, rx_oversize, rx_preamble, rx_overflow;
    wire [31:0] rx_media, rx_ps, rx_ps_drop, rx_events;
    wire [31:0] tx_frames, tx_media, tx_ps, tx_abort, tx_ps_drop, tx_events;
    tunnel_mac_rx #(.PS_BYTES(PS_RX_BYTES), .PIPELINE_NS(RX_PIPELINE_NS)) receiver (
        .clk(clk), .rst(rst), .entry_valid(entry_valid), .entry(entry),
        .enable(rx_enable), .media_enable(media_enable), .path(path),
        .media_port(media_port), .latency_ns(rx_latency_ns),
        .ptp_seconds(ptp_seconds), .ptp_nanoseconds(ptp_nanoseconds), .ptp_fraction(ptp_fraction),
        .ptp_epoch(ptp_epoch), .ptp_now_ns(ptp_now_ns), .ptp_time_valid(ptp_time_valid),
        .ptp_timeline(ptp_timeline),
        .mac_valid(media_rx_valid), .mac_ready(media_rx_ready), .mac_data(media_rx_data),
        .mac_last(media_rx_last), .mac_frame_ok(media_rx_frame_ok), .mac_path(media_rx_path),
        .mac_arrival_ns(media_rx_arrival_ns), .mac_packet_id(media_rx_packet_id),
        .m_axis_tvalid(m_axis_rx_tvalid), .m_axis_tready(m_axis_rx_tready),
        .m_axis_tdata(m_axis_rx_tdata), .m_axis_tlast(m_axis_rx_tlast),
        .event_valid(rx_event_valid), .event_record(rx_event_record),
        .good_count(rx_good), .fcs_count(rx_fcs), .phy_error_count(rx_phy),
        .runt_count(rx_runt), .oversize_count(rx_oversize), .preamble_count(rx_preamble),
        .overflow_count(rx_overflow), .media_count(rx_media), .ps_count(rx_ps),
        .ps_drop_count(rx_ps_drop), .event_count(rx_events)
    );
    tunnel_mac_tx #(.PS_BYTES(PS_TX_BYTES), .PIPELINE_NS(TX_PIPELINE_NS)) transmitter (
        .clk(clk), .rst(rst), .enable(tx_enable), .path(path), .latency_ns(tx_latency_ns),
        .ptp_seconds(ptp_seconds), .ptp_nanoseconds(ptp_nanoseconds), .ptp_fraction(ptp_fraction),
        .ptp_epoch(ptp_epoch), .ptp_now_ns(ptp_now_ns), .ptp_time_valid(ptp_time_valid),
        .ptp_timeline(ptp_timeline),
        .s_axis_tvalid(s_axis_tx_tvalid), .s_axis_tready(s_axis_tx_tready),
        .s_axis_tdata(s_axis_tx_tdata), .s_axis_tlast(s_axis_tx_tlast),
        .media_valid(media_tx_valid), .media_ready(media_tx_ready), .media_data(media_tx_data),
        .media_last(media_tx_last), .media_abort(media_tx_abort),
        .gmii_txd(gmii_txd), .gmii_tx_en(gmii_tx_en), .gmii_tx_er(gmii_tx_er),
        .event_valid(tx_event_valid), .event_record(tx_event_record),
        .frame_count(tx_frames), .media_count(tx_media), .ps_count(tx_ps),
        .abort_count(tx_abort), .ps_drop_count(tx_ps_drop), .event_count(tx_events)
    );

    // ---- Timestamp queues: bounded, never overwrite; a lost event is counted ----
    wire rx_ts_ready, rx_ts_valid, tx_ts_ready, tx_ts_valid, rx_ts_overflow, tx_ts_overflow;
    wire [373:0] rx_ts_head, tx_ts_head;
    wire [31:0] rx_ts_level, rx_ts_dropped, rx_ts_flushed, tx_ts_level, tx_ts_dropped, tx_ts_flushed;
    wire rx_ts_pop, tx_ts_pop;
    tunnel_timestamp_queue #(.DEPTH(TS_DEPTH)) rx_queue (
        .clk(clk), .rst(rst), .flush(ptp_flush), .enabled(rx_ts_enable),
        .in_valid(rx_event_valid), .dropped(rx_event_valid && rx_ts_enable && !rx_ts_ready),
        .in_ready(rx_ts_ready), .in_data(rx_event_record),
        .out_valid(rx_ts_valid), .out_ready(rx_ts_pop), .out_data(rx_ts_head),
        .level(rx_ts_level), .overflow_count(rx_ts_dropped), .flushed_count(rx_ts_flushed),
        .overflow(rx_ts_overflow)
    );
    tunnel_timestamp_queue #(.DEPTH(TS_DEPTH)) tx_queue (
        .clk(clk), .rst(rst), .flush(ptp_flush), .enabled(tx_ts_enable),
        .in_valid(tx_event_valid), .dropped(tx_event_valid && tx_ts_enable && !tx_ts_ready),
        .in_ready(tx_ts_ready), .in_data(tx_event_record),
        .out_valid(tx_ts_valid), .out_ready(tx_ts_pop), .out_data(tx_ts_head),
        .level(tx_ts_level), .overflow_count(tx_ts_dropped), .flushed_count(tx_ts_flushed),
        .overflow(tx_ts_overflow)
    );
    assign irq = irq_enable && (rx_ts_valid || tx_ts_valid);

    // ---- AXI4-Lite: one write and one read outstanding; full-word writes only ----
    // A write takes effect on the edge that issues its response. A read is
    // not accepted while a write is being collected, so it sees that write.
    reg aw_full, w_full;
    reg [11:0] aw_addr;
    reg [31:0] w_data;
    reg [3:0] w_strb;
    reg write_allowed;
    reg [31:0] read_data;
    reg [1:0] read_resp;
    assign s_axi_awready = !rst && !aw_full && !s_axi_bvalid;
    assign s_axi_wready = !rst && !w_full && !s_axi_bvalid;
    assign s_axi_arready = !rst && !s_axi_rvalid && !aw_full && !w_full;
    wire write_now = aw_full && w_full && !s_axi_bvalid;
    assign rx_ts_pop = write_now && write_allowed && aw_addr == 12'h130;
    assign tx_ts_pop = write_now && write_allowed && aw_addr == 12'h170;
    wire [383:0] rx_head_words = {10'd0, rx_ts_head};
    wire [383:0] tx_head_words = {10'd0, tx_ts_head};

    always @* begin
        write_allowed = 0;
        if (w_strb == 4'hf) begin
            case (aw_addr)
                12'h010: write_allowed = w_data[31:7] == 0;
                12'h014: write_allowed = w_data[31:16] == 0 && w_data[15:0] != 0 &&
                    w_data[15:0] != 16'd319 && w_data[15:0] != 16'd320;
                12'h018, 12'h01c: write_allowed = w_data[31:16] == 0;
                12'h130: write_allowed = w_data == 32'd1 && rx_ts_valid;
                12'h170: write_allowed = w_data == 32'd1 && tx_ts_valid;
                default: write_allowed = 0;
            endcase
        end
    end

    always @* begin
        read_resp = OKAY;
        read_data = 0;
        if (s_axi_araddr >= 12'h100 && s_axi_araddr < 12'h130 && s_axi_araddr[1:0] == 0)
            read_data = rx_head_words[32 * s_axi_araddr[5:2] +: 32];
        else if (s_axi_araddr >= 12'h140 && s_axi_araddr < 12'h170 && s_axi_araddr[1:0] == 0)
            read_data = tx_head_words[32 * s_axi_araddr[5:2] +: 32];
        else case (s_axi_araddr)
            12'h000: read_data = 32'h544d4143; // "TMAC"
            12'h004: read_data = 32'h00010000; // ABI 1.0
            12'h008: read_data = RX_PIPELINE_NS;
            12'h00c: read_data = TX_PIPELINE_NS;
            12'h010: read_data = {25'd0, irq_enable, path, tx_ts_enable, rx_ts_enable,
                                  media_enable, tx_enable, rx_enable};
            12'h014: read_data = {16'd0, media_port};
            12'h018: read_data = {16'd0, rx_latency_ns};
            12'h01c: read_data = {16'd0, tx_latency_ns};
            12'h020: read_data = {27'd0, ptp_time_valid, tx_ts_overflow, rx_ts_overflow,
                                  tx_ts_valid, rx_ts_valid};
            12'h024: read_data = rx_ts_level;
            12'h028: read_data = tx_ts_level;
            12'h02c: read_data = rx_ts_dropped;
            12'h030: read_data = rx_ts_flushed;
            12'h034: read_data = tx_ts_dropped;
            12'h038: read_data = tx_ts_flushed;
            12'h03c: read_data = {8'(TS_DEPTH), 8'($clog2(PS_RX_BYTES)), 8'($clog2(PS_TX_BYTES)), 8'd0};
            12'h040: read_data = rx_good;
            12'h044: read_data = rx_fcs;
            12'h048: read_data = rx_phy;
            12'h04c: read_data = rx_runt;
            12'h050: read_data = rx_oversize;
            12'h054: read_data = rx_preamble;
            12'h058: read_data = rx_overflow;
            12'h05c: read_data = rx_media;
            12'h060: read_data = rx_ps;
            12'h064: read_data = rx_ps_drop;
            12'h068: read_data = rx_events;
            12'h080: read_data = tx_frames;
            12'h084: read_data = tx_media;
            12'h088: read_data = tx_ps;
            12'h08c: read_data = tx_abort;
            12'h090: read_data = tx_ps_drop;
            12'h094: read_data = tx_events;
            default: read_resp = SLVERR;
        endcase
    end

    always @(posedge clk) begin
        if (rst) begin
            aw_full <= 0; w_full <= 0; aw_addr <= 0; w_data <= 0; w_strb <= 0;
            s_axi_bvalid <= 0; s_axi_bresp <= OKAY;
            s_axi_rvalid <= 0; s_axi_rresp <= OKAY; s_axi_rdata <= 0;
            rx_enable <= 0; tx_enable <= 0; media_enable <= 0; rx_ts_enable <= 0;
            tx_ts_enable <= 0; path <= 0; irq_enable <= 0;
            media_port <= 0; rx_latency_ns <= 0; tx_latency_ns <= 0;
        end else begin
            if (s_axi_awvalid && s_axi_awready) begin
                aw_full <= 1;
                aw_addr <= s_axi_awaddr;
            end
            if (s_axi_wvalid && s_axi_wready) begin
                w_full <= 1;
                w_data <= s_axi_wdata;
                w_strb <= s_axi_wstrb;
            end
            if (s_axi_bvalid && s_axi_bready) s_axi_bvalid <= 0;
            if (write_now) begin
                aw_full <= 0;
                w_full <= 0;
                s_axi_bvalid <= 1;
                s_axi_bresp <= write_allowed ? OKAY : SLVERR;
                if (write_allowed) begin
                    case (aw_addr)
                        12'h010: {irq_enable, path, tx_ts_enable, rx_ts_enable,
                                  media_enable, tx_enable, rx_enable} <= w_data[6:0];
                        12'h014: media_port <= w_data[15:0];
                        12'h018: rx_latency_ns <= w_data[15:0];
                        12'h01c: tx_latency_ns <= w_data[15:0];
                        default: begin end // 0x130/0x170 pop through rx_ts_pop/tx_ts_pop
                    endcase
                end
            end
            if (s_axi_rvalid && s_axi_rready) s_axi_rvalid <= 0;
            if (s_axi_arvalid && s_axi_arready) begin
                s_axi_rvalid <= 1;
                s_axi_rdata <= read_data;
                s_axi_rresp <= read_resp;
            end
        end
    end
endmodule
