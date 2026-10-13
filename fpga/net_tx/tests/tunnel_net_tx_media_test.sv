// Verification-only, one-clock composition using frozen production sources.
module tunnel_net_tx_media_test #(
    parameter integer CHANNELS = 2,
    parameter integer PACKET_SLOTS = 4
) (
    input wire clk, rst, clock_step, cfg_valid,
    input wire [79:0] now_ns,
    input wire source_valid,
    input wire signed [23:0] source_data,
    input wire [15:0] source_channel,
    input wire [63:0] source_time,
    input wire source_last,
    output wire source_ready,
    input wire frame_ready, payload_ready,
    output wire mac_valid, mac_ready_actual,
    output wire [7:0] mac_data,
    output wire mac_last, mac_abort, mac_path,
    output wire [31:0] mac_packet_id, mac_epoch,
    output wire [79:0] mac_time_ns,
    output wire [10:0] mac_frame_length,
    output wire rx_valid, rx_last, rx_empty, rx_path, rx_frame_ok,
    output wire [7:0] rx_data,
    output wire [31:0] rx_packet_id,
    output wire [79:0] rx_arrival_ns,
    output wire [5:0] rx_dscp,
    output wire [31:0] tx_accepted, tx_rejected, tx_sent, rx_accepted, rx_rejected, rx_overflow, media_tx_errors,
    output wire configuration_error
);
    wire unused_core_cfg_ready, core_cfg_error, unused_core_rx_ready, unused_present_ready, unused_sample_valid;
    wire signed [23:0] unused_sample_data;
    wire [15:0] unused_sample_channel;
    wire [63:0] unused_sample_time;
    wire unused_sample_last, unused_sample_missing;
    wire [31:0] unused_received, unused_duplicate, unused_late, unused_lost, unused_invalid, unused_unknown, unused_generation, unused_mismatch;
    wire tx_valid, tx_ready, tx_last;
    wire [7:0] tx_data;
    tunnel_media_engine #(.CHANNELS(CHANNELS), .PACKET_SAMPLES(3), .RATE_HZ(96000)) core (
        .clk(clk), .rst(rst), .clock_step(clock_step), .time_valid(1'b1), .now_ns(now_ns),
        .cfg_valid(cfg_valid), .cfg_flow_id(32'd42), .cfg_generation(16'd7), .cfg_activate(64'd96000),
        .cfg_ready(unused_core_cfg_ready), .cfg_error(core_cfg_error),
        .rx_valid(1'b0), .rx_data(8'd0), .rx_last(1'b0), .rx_path(1'b0), .rx_frame_ok(1'b0), .rx_empty(1'b0),
        .rx_arrival_ns(80'd0), .rx_ready(unused_core_rx_ready),
        .present_valid(1'b0), .present_time(64'd0), .present_ready(unused_present_ready),
        .sample_ready(1'b1), .sample_valid(unused_sample_valid), .sample_data(unused_sample_data),
        .sample_channel(unused_sample_channel), .sample_time(unused_sample_time), .sample_last(unused_sample_last), .sample_missing(unused_sample_missing),
        .tx_sample_valid(source_valid), .tx_sample_data(source_data), .tx_sample_channel(source_channel),
        .tx_sample_time(source_time), .tx_sample_last(source_last), .tx_sample_ready(source_ready),
        .tx_ready(tx_ready), .tx_valid(tx_valid), .tx_data(tx_data), .tx_last(tx_last),
        .received_count(unused_received), .duplicate_count(unused_duplicate), .late_count(unused_late), .lost_count(unused_lost),
        .invalid_count(unused_invalid), .unknown_flow_count(unused_unknown), .wrong_generation_count(unused_generation),
        .path_mismatch_count(unused_mismatch), .tx_error_count(media_tx_errors)
    );
    reg [31:0] sequence_id;
    reg [79:0] packet_time;
    reg collecting;
    wire [79:0] tx_timestamp = collecting ? packet_time : now_ns;
    always @(posedge clk) begin
        if (rst || clock_step) begin
            sequence_id <= 0; packet_time <= 0; collecting <= 0;
        end else if (tx_valid && tx_ready) begin
            if (!collecting) packet_time <= now_ns;
            collecting <= !tx_last;
            if (tx_last) sequence_id <= sequence_id + 1'b1;
        end
    end
    wire unused_tx_cfg_ready, net_cfg_error, unused_tx_reject_valid;
    wire [2:0] unused_tx_reject_reason;
    wire [31:0] unused_tx_reject_id;
    tunnel_net_tx #(.PACKET_SLOTS(PACKET_SLOTS)) net_tx (
        .clk(clk), .rst(rst), .clock_step(clock_step), .cfg_valid(cfg_valid), .cfg_ready(unused_tx_cfg_ready), .cfg_error(net_cfg_error),
        .cfg_src_mac(48'h020000000002), .cfg_dst_mac(48'h020000000001), .cfg_src_ip(32'hc0000202), .cfg_dst_ip(32'hc0000201),
        .cfg_src_port(16'd5140), .cfg_dst_port(16'd5140), .cfg_dscp(6'd34), .cfg_multicast(1'b0), .cfg_resolved(1'b1),
        .cfg_udp_zero(1'b0), .cfg_tagged(1'b0), .cfg_vlan_tci(16'd84), .cfg_path(1'b0), .cfg_epoch(32'd7),
        .tx_valid(tx_valid), .tx_ready(tx_ready), .tx_data(tx_data), .tx_last(tx_last), .tx_empty(1'b0), .tx_abort(1'b0),
        .tx_packet_id(sequence_id), .tx_time_ns(tx_timestamp),
        .mac_valid(mac_valid), .mac_ready(mac_ready_actual), .mac_data(mac_data), .mac_last(mac_last), .mac_abort(mac_abort),
        .mac_path(mac_path), .mac_packet_id(mac_packet_id), .mac_epoch(mac_epoch), .mac_time_ns(mac_time_ns), .mac_frame_length(mac_frame_length),
        .accepted_count(tx_accepted), .rejected_count(tx_rejected), .sent_count(tx_sent),
        .reject_valid(unused_tx_reject_valid), .reject_reason(unused_tx_reject_reason), .reject_packet_id(unused_tx_reject_id)
    );
    wire net_rx_ready, unused_rx_cfg_ready, rx_cfg_error, unused_rx_reject_valid;
    wire [3:0] unused_rx_reject_reason;
    wire [31:0] unused_rx_reject_id;
    assign mac_ready_actual = frame_ready && net_rx_ready;
    assign configuration_error = core_cfg_error || net_cfg_error || rx_cfg_error;
    tunnel_net_rx #(.PACKET_SLOTS(PACKET_SLOTS)) net_rx (
        .clk(clk), .rst(rst || clock_step), .cfg_valid(cfg_valid), .cfg_ready(unused_rx_cfg_ready), .cfg_error(rx_cfg_error),
        .cfg_local_mac(48'h020000000001), .cfg_local_ip(32'hc0000201), .cfg_media_port(16'd5140),
        .cfg_unicast(1'b1), .cfg_multicast(1'b0), .cfg_group_ip(32'hef54002a),
        .cfg_untagged(1'b1), .cfg_tagged(1'b0), .cfg_vlan_id(12'd84),
        .mac_valid(mac_valid && frame_ready), .mac_ready(net_rx_ready), .mac_data(mac_data), .mac_last(mac_last),
        .mac_frame_ok(1'b1), .mac_abort(mac_abort), .mac_path(mac_path), .mac_arrival_ns(mac_time_ns), .mac_packet_id(mac_packet_id),
        .rx_valid(rx_valid), .rx_ready(payload_ready), .rx_data(rx_data), .rx_last(rx_last), .rx_empty(rx_empty),
        .rx_path(rx_path), .rx_frame_ok(rx_frame_ok), .rx_packet_id(rx_packet_id), .rx_arrival_ns(rx_arrival_ns), .rx_dscp(rx_dscp),
        .accepted_count(rx_accepted), .rejected_count(rx_rejected), .overflow_count(rx_overflow),
        .reject_valid(unused_rx_reject_valid), .reject_reason(unused_rx_reject_reason), .reject_packet_id(unused_rx_reject_id)
    );
endmodule
