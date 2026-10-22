// Receive MAC after the clock crossing. It consumes one entry per clock and
// never stalls. It checks FCS and length, removes the FCS, classifies frames,
// timestamps byte 0 and feeds two lanes:
//   media lane: frames classified as media go to tunnel_net_rx (mac_* ports)
//     with the FCS verdict on the last byte; other frames are discarded here;
//   PS lane: good non-media frames, store-and-forward, AXI4-Stream bytes.
// See ../README.md for the frame rules, counters and timestamp points.
module tunnel_mac_rx #(
    parameter integer PS_BYTES = 4096,
    parameter integer PIPELINE_NS = 52
) (
    input wire clk, rst,
    input wire entry_valid,
    input wire [9:0] entry,
    input wire enable, media_enable, path,
    input wire [15:0] media_port, latency_ns,
    input wire [47:0] ptp_seconds,
    input wire [31:0] ptp_nanoseconds, ptp_fraction, ptp_epoch,
    input wire [79:0] ptp_now_ns,
    input wire ptp_time_valid,
    input wire [63:0] ptp_timeline,
    output wire mac_valid,
    input wire mac_ready,
    output wire [7:0] mac_data,
    output wire mac_last, mac_frame_ok, mac_path,
    output wire [79:0] mac_arrival_ns,
    output wire [31:0] mac_packet_id,
    output reg m_axis_tvalid,
    input wire m_axis_tready,
    output reg [7:0] m_axis_tdata,
    output reg m_axis_tlast,
    output reg event_valid,
    output reg [373:0] event_record,
    output reg [31:0] good_count, fcs_count, phy_error_count, runt_count, oversize_count,
    output reg [31:0] preamble_count, overflow_count, media_count, ps_count, ps_drop_count,
    output reg [31:0] event_count
);
    localparam [31:0] RESIDUE = 32'hdebb20e3;
    localparam integer PS_BITS = $clog2(PS_BYTES);
    localparam integer MAX_DATA = 1518; // 1522 with FCS: one 802.1Q tag (NET-08, NET-14)
    generate
        if (PS_BYTES < 2048 || PS_BYTES != (1 << PS_BITS) || PIPELINE_NS < 0) begin : bad_parameters
            TUNNEL_MAC_RX_UNSUPPORTED_PARAMETERS invalid_parameters();
        end
    endgenerate

    // ---- Input: frame state, CRC, length, FCS removal ----
    wire entry_end = entry[9];
    wire entry_error = entry[8];
    wire [7:0] entry_data = entry[7:0];
    wire data_in = entry_valid && !entry_end;
    wire end_in = entry_valid && entry_end;
    reg in_frame, skip, phy_error;
    wire start = data_in && !in_frame;
    reg [10:0] length, emitted;
    reg [31:0] crc, frame_number, current_number;
    reg [7:0] hold [0:4];
    reg [2:0] held;
    reg frame_path;
    reg [31:0] frame_epoch;
    reg [63:0] frame_timeline;
    wire [31:0] crc_next;
    tunnel_mac_crc crc_unit (.crc_in(start ? 32'hffffffff : crc), .data(entry_data), .crc_out(crc_next));
    wire runt = length < 11'd64;
    wire oversize = length > 11'(MAX_DATA + 4);
    wire frame_good = !entry_data[1] && !phy_error && !runt && !oversize && crc == RESIDUE;
    wire emit_data = data_in && in_frame && !skip && held == 3'd5 && emitted < 11'(MAX_DATA);
    wire emit_end = end_in && in_frame && !skip && held == 3'd5;

    // Emission stage, one clock after the input: bytes without FCS.
    reg e_valid, e_first, e_last, e_ok;
    reg [7:0] e_data;

    wire parse_valid = data_in && (start ? enable : !skip);
    wire decided, media, ptp_event;
    wire [3:0] ptp_type;
    wire [15:0] ptp_sequence;
    wire [79:0] ptp_identity;
    tunnel_mac_parse parser (
        .clk(clk), .rst(rst), .valid(parse_valid), .start(start), .data(entry_data),
        .media_enable(media_enable), .media_port(media_port),
        .decided(decided), .media(media), .ptp_event(ptp_event), .ptp_type(ptp_type),
        .ptp_sequence(ptp_sequence), .ptp_identity(ptp_identity)
    );

    wire [47:0] stamp_seconds;
    wire [31:0] stamp_nanoseconds, stamp_fraction;
    wire [79:0] stamp_now_ns;
    wire stamp_valid;
    tunnel_mac_time_offset stamp (
        .clk(clk), .rst(rst), .capture(start && enable),
        .seconds(ptp_seconds), .nanoseconds(ptp_nanoseconds), .fraction(ptp_fraction),
        .now_ns(ptp_now_ns), .time_valid(ptp_time_valid),
        .offset_ns(-(32'(PIPELINE_NS) + {16'd0, latency_ns})),
        .out_seconds(stamp_seconds), .out_nanoseconds(stamp_nanoseconds),
        .out_fraction(stamp_fraction), .out_now_ns(stamp_now_ns), .out_valid(stamp_valid)
    );

    integer i;
    always @(posedge clk) begin
        if (rst) begin
            in_frame <= 0; skip <= 0; phy_error <= 0;
            length <= 0; emitted <= 0; crc <= 0; held <= 0;
            frame_number <= 0; current_number <= 0;
            frame_path <= 0; frame_epoch <= 0; frame_timeline <= 0;
            for (i = 0; i < 5; i = i + 1) hold[i] <= 0;
            e_valid <= 0; e_first <= 0; e_last <= 0; e_ok <= 0; e_data <= 0;
            good_count <= 0; fcs_count <= 0; phy_error_count <= 0; runt_count <= 0;
            oversize_count <= 0; preamble_count <= 0; overflow_count <= 0;
        end else begin
            e_valid <= emit_data || emit_end;
            e_first <= emitted == 0;
            e_last <= emit_end;
            e_ok <= emit_end && frame_good;
            e_data <= hold[0];
            if (data_in) begin
                for (i = 0; i < 4; i = i + 1) hold[i] <= hold[i + 1];
                hold[4] <= entry_data;
                crc <= crc_next;
            end
            if (start) begin
                in_frame <= 1;
                skip <= !enable;
                phy_error <= entry_error;
                length <= 1;
                held <= 1;
                emitted <= 0;
                current_number <= frame_number;
                frame_number <= frame_number + 1'b1;
                frame_path <= path; frame_epoch <= ptp_epoch; frame_timeline <= ptp_timeline;
            end else if (data_in && in_frame) begin
                phy_error <= phy_error || entry_error;
                if (length != 11'h7ff) length <= length + 1'b1;
                if (held != 3'd5) held <= held + 1'b1;
                if (emit_data) emitted <= emitted + 1'b1;
            end else if (end_in) begin
                in_frame <= 0;
                if (in_frame && !skip) begin
                    if (entry_data[1]) overflow_count <= overflow_count + 1'b1;
                    else if (phy_error) phy_error_count <= phy_error_count + 1'b1;
                    else if (runt) runt_count <= runt_count + 1'b1;
                    else if (oversize) oversize_count <= oversize_count + 1'b1;
                    else if (crc != RESIDUE) fcs_count <= fcs_count + 1'b1;
                    else good_count <= good_count + 1'b1;
                end else if (!in_frame) begin
                    if (entry_data[0]) preamble_count <= preamble_count + 1'b1;
                    if (entry_data[1]) overflow_count <= overflow_count + 1'b1;
                end
            end
        end
    end

    // ---- Media lane: hold bytes until the media decision, then forward or drop ----
    // Bytes wait at most until the UDP destination port (byte 41), so 64
    // entries never fill: the lane drains one byte per clock once decided.
    reg [9:0] lane [0:63];
    reg [6:0] lane_write, lane_read;
    reg [113:0] decisions [0:3];
    reg [2:0] decision_write, decision_read;
    reg decision_pushed;
    wire lane_empty = lane_write == lane_read;
    wire [9:0] lane_head = lane[lane_read[5:0]];
    wire decision_empty = decision_write == decision_read;
    wire [113:0] decision = decisions[decision_read[1:0]];
    wire head_ready = !lane_empty && !decision_empty;
    wire lane_pop = head_ready && (!decision[113] || mac_ready);
    wire push_late = e_valid && e_last && !decision_pushed;
    wire push_early = in_frame && !skip && decided && !decision_pushed;
    assign mac_valid = head_ready && decision[113];
    assign mac_data = lane_head[7:0];
    assign mac_last = lane_head[9];
    assign mac_frame_ok = lane_head[8];
    assign mac_path = decision[112];
    assign mac_arrival_ns = decision[111:32];
    assign mac_packet_id = decision[31:0];

    always @(posedge clk) begin
        if (e_valid) lane[lane_write[5:0]] <= {e_last, e_ok, e_data};
        if (push_late || push_early)
            decisions[decision_write[1:0]] <= {media, frame_path, stamp_now_ns, current_number};
    end
    always @(posedge clk) begin
        if (rst) begin
            lane_write <= 0; lane_read <= 0; decision_write <= 0; decision_read <= 0;
            decision_pushed <= 0; media_count <= 0;
        end else begin
            if (e_valid) lane_write <= lane_write + 1'b1;
            if (lane_pop) lane_read <= lane_read + 1'b1;
            if (push_late || push_early) decision_write <= decision_write + 1'b1;
            if (e_valid && e_last) decision_pushed <= 0;
            else if (push_early) decision_pushed <= 1;
            if (lane_pop && mac_last) begin
                decision_read <= decision_read + 1'b1;
                if (decision[113]) media_count <= media_count + 1'b1;
            end
        end
    end

    // ---- PS lane: store-and-forward, commit good non-media frames only ----
    reg [8:0] ps_ram [0:PS_BYTES-1];
    reg [PS_BITS:0] ps_write, ps_commit, ps_read;
    reg ps_lost;
    wire ps_space = (ps_write - ps_read) != (PS_BITS+1)'(PS_BYTES);
    wire ps_frame_lost = (ps_lost && !e_first) || !ps_space;
    wire ps_store = e_valid && !media && !ps_frame_lost;
    wire ps_commit_now = e_valid && e_last && e_ok && !media && !ps_frame_lost;
    wire ps_available = ps_read != ps_commit;
    wire ps_load = ps_available && (!m_axis_tvalid || m_axis_tready);
    always @(posedge clk) begin
        if (ps_store) ps_ram[ps_write[PS_BITS-1:0]] <= {e_last, e_data};
        if (ps_load) {m_axis_tlast, m_axis_tdata} <= ps_ram[ps_read[PS_BITS-1:0]];
    end
    always @(posedge clk) begin
        if (rst) begin
            ps_write <= 0; ps_commit <= 0; ps_read <= 0; ps_lost <= 0;
            m_axis_tvalid <= 0;
            ps_count <= 0; ps_drop_count <= 0; event_count <= 0;
            event_valid <= 0; event_record <= 0;
        end else begin
            event_valid <= 0;
            if (ps_load) begin
                m_axis_tvalid <= 1;
                ps_read <= ps_read + 1'b1;
            end else if (m_axis_tready) m_axis_tvalid <= 0;
            if (e_valid) begin
                ps_lost <= !e_last && ps_frame_lost;
                if (ps_store) ps_write <= ps_write + 1'b1;
                if (e_last) begin
                    if (ps_commit_now) begin
                        ps_write <= ps_write + 1'b1;
                        ps_commit <= ps_write + 1'b1;
                        ps_count <= ps_count + 1'b1;
                        if (ptp_event) begin
                            event_valid <= 1;
                            event_count <= event_count + 1'b1;
                            event_record <= {frame_timeline, frame_epoch, ptp_identity, frame_path,
                                ptp_type, ptp_sequence, 32'd0, ps_count, stamp_valid,
                                stamp_seconds, stamp_nanoseconds, stamp_fraction};
                        end
                    end else begin
                        ps_write <= ps_commit;
                        if (e_ok && !media) ps_drop_count <= ps_drop_count + 1'b1;
                    end
                end
            end
        end
    end

    `ifdef VERILATOR
    always @(posedge clk) begin
        if (!rst) begin
            assert (!e_valid || 7'(lane_write - lane_read) < 7'd64);
            assert (!(push_late || push_early) || 3'(decision_write - decision_read) < 3'd4);
        end
    end
    `endif
endmodule
