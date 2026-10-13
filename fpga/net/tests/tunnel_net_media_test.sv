// Verification-only composition of the new boundary with the real media RTL.
module tunnel_net_media_test #(
    parameter integer PACKET_SLOTS = 4
) (
    input wire clk, rst,
    input wire cfg_valid,
    output wire cfg_ready, cfg_error,
    input wire [47:0] cfg_local_mac,
    input wire [31:0] cfg_local_ip,
    input wire [15:0] cfg_media_port,
    input wire cfg_unicast, cfg_multicast,
    input wire [31:0] cfg_group_ip,
    input wire cfg_untagged, cfg_tagged,
    input wire [11:0] cfg_vlan_id,
    input wire mac_valid,
    output wire mac_ready,
    input wire [7:0] mac_data,
    input wire mac_last, mac_frame_ok, mac_abort, mac_path,
    input wire [79:0] mac_arrival_ns,
    input wire [31:0] mac_packet_id,
    output wire rx_valid,
    input wire rx_ready,
    output wire rx_ready_actual,
    output wire [7:0] rx_data,
    output wire rx_last, rx_frame_ok, rx_empty, rx_path,
    output wire [79:0] rx_arrival_ns,
    output wire [31:0] rx_packet_id,
    output wire [5:0] rx_dscp,
    output wire [31:0] accepted_count, rejected_count, overflow_count,
    output wire reject_valid,
    output wire [3:0] reject_reason,
    output wire [31:0] reject_packet_id,
    output wire [31:0] media_received, media_invalid, media_unknown,
    output wire [31:0] media_generation, media_late, media_duplicate, media_path_mismatch
);
    wire core_ready;
    assign rx_ready_actual = rx_ready && core_ready;
    tunnel_net_rx #(.PACKET_SLOTS(PACKET_SLOTS)) net_rx (
        .clk(clk), .rst(rst), .cfg_valid(cfg_valid), .cfg_ready(cfg_ready), .cfg_error(cfg_error),
        .cfg_local_mac(cfg_local_mac), .cfg_local_ip(cfg_local_ip), .cfg_media_port(cfg_media_port),
        .cfg_unicast(cfg_unicast), .cfg_multicast(cfg_multicast), .cfg_group_ip(cfg_group_ip),
        .cfg_untagged(cfg_untagged), .cfg_tagged(cfg_tagged), .cfg_vlan_id(cfg_vlan_id),
        .mac_valid(mac_valid), .mac_ready(mac_ready), .mac_data(mac_data), .mac_last(mac_last),
        .mac_frame_ok(mac_frame_ok), .mac_abort(mac_abort), .mac_path(mac_path),
        .mac_arrival_ns(mac_arrival_ns), .mac_packet_id(mac_packet_id),
        .rx_valid(rx_valid), .rx_ready(rx_ready_actual), .rx_data(rx_data), .rx_last(rx_last),
        .rx_frame_ok(rx_frame_ok), .rx_empty(rx_empty), .rx_path(rx_path),
        .rx_arrival_ns(rx_arrival_ns), .rx_packet_id(rx_packet_id), .rx_dscp(rx_dscp),
        .accepted_count(accepted_count), .rejected_count(rejected_count), .overflow_count(overflow_count),
        .reject_valid(reject_valid), .reject_reason(reject_reason), .reject_packet_id(reject_packet_id)
    );
    wire unused_cfg_ready, unused_cfg_error, unused_present_ready, unused_sample_valid;
    wire signed [23:0] unused_sample_data;
    wire [15:0] unused_sample_channel;
    wire [63:0] unused_sample_time;
    wire unused_sample_last, unused_sample_missing, unused_tx_sample_ready;
    wire unused_tx_valid, unused_tx_last;
    wire [7:0] unused_tx_data;
    wire [31:0] unused_lost, unused_tx_errors;
    tunnel_media_engine core (
        .clk(clk), .rst(rst), .clock_step(1'b0), .time_valid(1'b1), .now_ns(80'd1000000000),
        .cfg_valid(cfg_valid && cfg_ready), .cfg_flow_id(32'd42), .cfg_generation(16'd7),
        .cfg_activate(64'd96000), .cfg_ready(unused_cfg_ready), .cfg_error(unused_cfg_error),
        .rx_valid(rx_valid && rx_ready), .rx_ready(core_ready), .rx_data(rx_data), .rx_last(rx_last),
        .rx_frame_ok(rx_frame_ok), .rx_empty(rx_empty), .rx_path(rx_path), .rx_arrival_ns(rx_arrival_ns),
        .present_valid(1'b0), .present_time(64'd0), .present_ready(unused_present_ready),
        .sample_ready(1'b1), .sample_valid(unused_sample_valid), .sample_data(unused_sample_data),
        .sample_channel(unused_sample_channel), .sample_time(unused_sample_time),
        .sample_last(unused_sample_last), .sample_missing(unused_sample_missing),
        .tx_sample_valid(1'b0), .tx_sample_data(24'd0), .tx_sample_channel(16'd0),
        .tx_sample_time(64'd0), .tx_sample_last(1'b0), .tx_sample_ready(unused_tx_sample_ready),
        .tx_ready(1'b1), .tx_valid(unused_tx_valid), .tx_data(unused_tx_data), .tx_last(unused_tx_last),
        .received_count(media_received), .duplicate_count(media_duplicate), .late_count(media_late),
        .lost_count(unused_lost), .invalid_count(media_invalid), .unknown_flow_count(media_unknown),
        .wrong_generation_count(media_generation), .path_mismatch_count(media_path_mismatch),
        .tx_error_count(unused_tx_errors)
    );
endmodule
