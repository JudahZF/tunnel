// Transmit MAC, 1000 Mb/s full duplex GMII. Two sources:
//   media: tunnel_net_tx mac_* output, cut-through, strict priority;
//   PS:    AXI4-Stream bytes, stored whole before transmission.
// Each frame: 7 x 0x55, 0xd5, data, zero padding to 60 bytes, FCS, then at
// least 12 idle bytes. A media frame that loses valid or asserts abort after
// its preamble starts ends with one TX_ER byte and no FCS.
// See ../README.md for the timestamp point and counters.
module tunnel_mac_tx #(
    parameter integer PS_BYTES = 4096,
    parameter integer PIPELINE_NS = 10
) (
    input wire clk, rst,
    input wire enable, path,
    input wire [15:0] latency_ns,
    input wire [47:0] ptp_seconds,
    input wire [31:0] ptp_nanoseconds, ptp_fraction, ptp_epoch,
    input wire [79:0] ptp_now_ns,
    input wire ptp_time_valid,
    input wire [63:0] ptp_timeline,
    input wire s_axis_tvalid,
    output wire s_axis_tready,
    input wire [7:0] s_axis_tdata,
    input wire s_axis_tlast,
    input wire media_valid,
    output wire media_ready,
    input wire [7:0] media_data,
    input wire media_last, media_abort,
    output reg [7:0] gmii_txd,
    output reg gmii_tx_en, gmii_tx_er,
    output reg event_valid,
    output reg [373:0] event_record,
    output reg [31:0] frame_count, media_count, ps_count, abort_count, ps_drop_count,
    output reg [31:0] event_count
);
    localparam integer PS_BITS = $clog2(PS_BYTES);
    localparam [2:0] IDLE = 3'd0, PREAMBLE = 3'd1, DATA = 3'd2, PAD = 3'd3, FCS = 3'd4, GAP = 3'd5;
    generate
        if (PS_BYTES < 4096 || PS_BYTES != (1 << PS_BITS) || PIPELINE_NS < 0) begin : bad_parameters
            TUNNEL_MAC_TX_UNSUPPORTED_PARAMETERS invalid_parameters();
        end
    endgenerate

    // ---- PS input: whole frames of 14..1518 bytes; others are dropped ----
    reg [8:0] ps_ram [0:PS_BYTES-1];
    reg [PS_BITS:0] in_write, in_commit, out_read;
    reg [10:0] in_length;
    reg in_drop;
    wire in_space = (in_write - out_read) != (PS_BITS+1)'(PS_BYTES);
    assign s_axis_tready = !rst && (in_drop || in_space);
    wire in_take = s_axis_tvalid && s_axis_tready;
    wire in_store = in_take && !in_drop && in_length != 11'd1518;
    wire in_good = in_store && s_axis_tlast && in_length >= 11'd13;

    reg [2:0] state;
    reg [3:0] count;
    reg source_media;
    reg [10:0] length;
    reg [31:0] crc;
    reg pf_valid, pf_last;
    reg [7:0] pf_data;
    wire pf_consume = state == DATA && !source_media;
    wire pf_load = out_read != in_commit && (!pf_valid || pf_consume);
    always @(posedge clk) begin
        if (in_store) ps_ram[in_write[PS_BITS-1:0]] <= {s_axis_tlast, s_axis_tdata};
        if (pf_load) {pf_last, pf_data} <= ps_ram[out_read[PS_BITS-1:0]];
    end

    // ---- Frame engine ----
    wire [7:0] source_data = source_media ? media_data : pf_data;
    wire source_last = source_media ? media_last : pf_last;
    wire source_ok = source_media ? media_valid && !media_abort : pf_valid;
    wire sending = state == DATA && source_ok;
    assign media_ready = !rst && state == DATA && source_media;
    wire [31:0] crc_next;
    tunnel_mac_crc crc_unit (.crc_in(crc), .data(state == PAD ? 8'd0 : source_data), .crc_out(crc_next));

    /* verilator lint_off UNUSEDSIGNAL */
    wire decided_unused, media_unused;
    /* verilator lint_on UNUSEDSIGNAL */
    wire ptp_event;
    wire [3:0] ptp_type;
    wire [15:0] ptp_sequence;
    wire [79:0] ptp_identity;
    tunnel_mac_parse parser (
        .clk(clk), .rst(rst), .valid(sending), .start(length == 0), .data(source_data),
        .media_enable(1'b0), .media_port(16'd0),
        .decided(decided_unused), .media(media_unused), .ptp_event(ptp_event), .ptp_type(ptp_type),
        .ptp_sequence(ptp_sequence), .ptp_identity(ptp_identity)
    );
    wire [47:0] stamp_seconds;
    wire [31:0] stamp_nanoseconds, stamp_fraction;
    /* verilator lint_off UNUSEDSIGNAL */
    wire [79:0] stamp_now_ns;
    /* verilator lint_on UNUSEDSIGNAL */
    wire stamp_valid;
    reg [31:0] frame_epoch;
    reg [63:0] frame_timeline;
    reg frame_path;
    tunnel_mac_time_offset stamp (
        .clk(clk), .rst(rst), .capture(sending && length == 0),
        .seconds(ptp_seconds), .nanoseconds(ptp_nanoseconds), .fraction(ptp_fraction),
        .now_ns(ptp_now_ns), .time_valid(ptp_time_valid),
        .offset_ns(32'(PIPELINE_NS) + {16'd0, latency_ns}),
        .out_seconds(stamp_seconds), .out_nanoseconds(stamp_nanoseconds),
        .out_fraction(stamp_fraction), .out_now_ns(stamp_now_ns), .out_valid(stamp_valid)
    );

    always @(posedge clk) begin
        if (rst) begin
            in_write <= 0; in_commit <= 0; out_read <= 0; in_length <= 0; in_drop <= 0;
            pf_valid <= 0;
            state <= IDLE; count <= 0; source_media <= 0; length <= 0; crc <= 0;
            gmii_txd <= 0; gmii_tx_en <= 0; gmii_tx_er <= 0;
            frame_epoch <= 0; frame_timeline <= 0; frame_path <= 0;
            event_valid <= 0; event_record <= 0;
            frame_count <= 0; media_count <= 0; ps_count <= 0; abort_count <= 0;
            ps_drop_count <= 0; event_count <= 0;
        end else begin
            if (in_take) begin
                if (s_axis_tlast) begin
                    in_length <= 0;
                    in_drop <= 0;
                    if (in_good) begin
                        in_write <= in_write + 1'b1;
                        in_commit <= in_write + 1'b1;
                    end else begin
                        in_write <= in_commit;
                        ps_drop_count <= ps_drop_count + 1'b1;
                    end
                end else if (in_store) begin
                    in_write <= in_write + 1'b1;
                    in_length <= in_length + 1'b1;
                end else in_drop <= 1;
            end
            if (pf_load) begin
                pf_valid <= 1;
                out_read <= out_read + 1'b1;
            end else if (pf_consume) pf_valid <= 0;

            event_valid <= 0;
            gmii_tx_er <= 0;
            case (state)
                IDLE: begin
                    gmii_tx_en <= 0;
                    gmii_txd <= 0;
                    if (enable && (media_valid || pf_valid)) begin
                        state <= PREAMBLE;
                        count <= 1;
                        source_media <= media_valid;
                        gmii_tx_en <= 1;
                        gmii_txd <= 8'h55;
                        crc <= 32'hffffffff;
                        length <= 0;
                    end
                end
                PREAMBLE: begin
                    if (count == 4'd7) begin
                        gmii_txd <= 8'hd5;
                        state <= DATA;
                    end else count <= count + 1'b1;
                end
                DATA: begin
                    count <= 0;
                    if (!source_ok) begin
                        gmii_txd <= 0;
                        gmii_tx_er <= 1;
                        state <= GAP;
                        abort_count <= abort_count + 1'b1;
                    end else begin
                        gmii_txd <= source_data;
                        crc <= crc_next;
                        length <= length + 1'b1;
                        if (length == 0) begin
                            frame_epoch <= ptp_epoch;
                            frame_timeline <= ptp_timeline;
                            frame_path <= path;
                        end
                        if (source_last) state <= length + 11'd1 < 11'd60 ? PAD : FCS;
                    end
                end
                PAD: begin
                    gmii_txd <= 0;
                    crc <= crc_next;
                    length <= length + 1'b1;
                    if (length + 11'd1 == 11'd60) state <= FCS;
                end
                FCS: begin
                    case (count[1:0])
                        2'd0: gmii_txd <= ~crc[7:0];
                        2'd1: gmii_txd <= ~crc[15:8];
                        2'd2: gmii_txd <= ~crc[23:16];
                        default: gmii_txd <= ~crc[31:24];
                    endcase
                    count <= count + 1'b1;
                    if (count == 4'd3) begin
                        state <= GAP;
                        count <= 0;
                        frame_count <= frame_count + 1'b1;
                        if (source_media) media_count <= media_count + 1'b1;
                        else ps_count <= ps_count + 1'b1;
                        if (ptp_event) begin
                            event_valid <= 1;
                            event_count <= event_count + 1'b1;
                            event_record <= {frame_timeline, frame_epoch, ptp_identity, frame_path,
                                ptp_type, ptp_sequence, 31'd0, source_media,
                                source_media ? media_count : ps_count, stamp_valid,
                                stamp_seconds, stamp_nanoseconds, stamp_fraction};
                        end
                    end
                end
                default: begin // GAP: 12 idle bytes
                    gmii_tx_en <= 0;
                    gmii_txd <= 0;
                    if (count == 4'd11) state <= IDLE;
                    else count <= count + 1'b1;
                end
            endcase
        end
    end
endmodule
