// Post-MAC media receive boundary. Byte 0 is destination MAC; FCS is stripped.
// See ../README.md for clock, abort, padding, queue and endpoint contracts.
module tunnel_net_rx #(
    parameter integer PACKET_SLOTS = 4
) (
    input wire clk, rst,
    input wire cfg_valid,
    output wire cfg_ready,
    output reg cfg_error,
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
    output reg rx_valid,
    input wire rx_ready,
    output wire [7:0] rx_data,
    output reg rx_last, rx_frame_ok, rx_empty, rx_path,
    output reg [79:0] rx_arrival_ns,
    output reg [31:0] rx_packet_id,
    output reg [5:0] rx_dscp,
    output reg [31:0] accepted_count, rejected_count, overflow_count,
    output reg reject_valid,
    output reg [3:0] reject_reason,
    output reg [31:0] reject_packet_id
);
    localparam integer SLOT_BITS = (PACKET_SLOTS < 2) ? 1 : $clog2(PACKET_SLOTS);
    localparam integer COUNT_BITS = $clog2(PACKET_SLOTS + 1);
    localparam integer PAYLOAD_BYTES = 1472; // 1500 - IPv4(20) - UDP(8)
    localparam integer RAM_BYTES = PACKET_SLOTS * PAYLOAD_BYTES;
    localparam integer ADDR_BITS = $clog2(RAM_BYTES);
    localparam [3:0] OK = 0, FCS = 1, LENGTH = 2, ETHERTYPE = 3,
        VLAN = 4, DESTINATION = 5, IPV4 = 6, FRAGMENT = 7,
        IP_CHECKSUM = 8, PORT = 9, UDP_LENGTH = 10, UDP_CHECKSUM = 11,
        OVERFLOW = 12, ABORT = 13, UNCONFIGURED = 14;

    function automatic [15:0] fold(input [31:0] value);
        reg [16:0] once;
        begin
            once = {1'b0, value[15:0]} + {1'b0, value[31:16]};
            fold = once[15:0] + {15'd0, once[16]};
        end
    endfunction
    function automatic [SLOT_BITS-1:0] next_slot(input [SLOT_BITS-1:0] slot);
        next_slot = (slot == SLOT_BITS'(PACKET_SLOTS - 1)) ? '0 : slot + 1'b1;
    endfunction

    reg configured, unicast_enabled, multicast_enabled, untagged_enabled, tagged_enabled;
    reg [47:0] local_mac;
    reg [31:0] local_ip, group_ip;
    reg [15:0] media_port;
    reg [11:0] vlan_id;
    reg active, dropping, oversized;
    reg [10:0] position;
    reg [47:0] dest_mac;
    reg [15:0] outer_type, inner_type;
    reg [11:0] vlan_tci;
    reg [7:0] ip_version_ihl, ip_ttl, ip_protocol;
    reg [5:0] ip_dscp;
    reg [15:0] ip_length, ip_flags, udp_port, udp_length, udp_checksum;
    reg [31:0] ip_source, ip_destination, ip_sum, udp_sum;
    reg [7:0] ip_high, udp_high;
    reg frame_path;
    reg [79:0] frame_arrival;
    reg [31:0] frame_id;

    wire has_vlan = outer_type == 16'h8100;
    wire [10:0] ip_start = has_vlan ? 11'd18 : 11'd14;
    wire [10:0] udp_start = ip_start + 11'd20;
    wire [10:0] ip_offset = position - ip_start;
    wire [10:0] udp_offset = position - udp_start;
    wire in_ip = position >= ip_start && ip_offset < 11'd20;
    wire in_udp = position >= udp_start &&
        (udp_offset < 11'd8 || {5'd0, udp_offset} < udp_length);
    wire [31:0] udp_sum_now = udp_sum +
        ((in_udp && udp_offset[0]) ? {16'd0, udp_high, mac_data} :
         ((in_udp && !udp_offset[0] && {5'd0, udp_offset} + 16'd1 == udp_length) ?
          {16'd0, mac_data, 8'd0} : 32'd0));
    wire [31:0] checksum_total = udp_sum_now +
        {16'd0, ip_source[31:16]} + {16'd0, ip_source[15:0]} +
        {16'd0, ip_destination[31:16]} + {16'd0, ip_destination[15:0]} +
        32'd17 + {16'd0, udp_length};
    wire [16:0] expected_bytes = {6'd0, ip_start} + {1'b0, ip_length};
    wire [16:0] frame_bytes = {6'd0, position} + 17'd1;
    // MACs may pad before or after VLAN insertion: 60 or 64 bytes, no FCS.
    wire [16:0] minimum_bytes = expected_bytes < 17'd60 ? 17'd60 : expected_bytes;
    wire [16:0] maximum_bytes = expected_bytes < (has_vlan ? 17'd64 : 17'd60) ?
        (has_vlan ? 17'd64 : 17'd60) : expected_bytes;
    wire unicast_match = unicast_enabled && dest_mac == local_mac && ip_destination == local_ip;
    wire multicast_match = multicast_enabled && ip_destination == group_ip &&
        dest_mac == {24'h01005e, 1'b0, group_ip[22:0]};

    reg [7:0] payload_ram [0:RAM_BYTES-1];
    reg [15:0] slot_length [0:PACKET_SLOTS-1];
    reg slot_path [0:PACKET_SLOTS-1];
    reg [79:0] slot_arrival [0:PACKET_SLOTS-1];
    reg [31:0] slot_id [0:PACKET_SLOTS-1];
    reg [5:0] slot_dscp [0:PACKET_SLOTS-1];
    reg [SLOT_BITS-1:0] write_slot, read_slot;
    reg [COUNT_BITS-1:0] queued;
    reg [10:0] output_offset;
    reg [7:0] read_word;
    wire [10:0] payload_offset = udp_offset - 11'd8;
    wire [ADDR_BITS-1:0] write_address = ADDR_BITS'(
        32'(write_slot) * PAYLOAD_BYTES + 32'(payload_offset));
    wire [ADDR_BITS-1:0] read_address = ADDR_BITS'(
        32'(read_slot) * PAYLOAD_BYTES + (rx_valid ? 32'(output_offset) + 32'd1 : 32'd0));
    wire pop = rx_valid && rx_ready && rx_last;
    wire read_enable = !rst && ((!rx_valid && queued != 0 && slot_length[read_slot] != 0) ||
                               (rx_valid && rx_ready && !rx_last));
    // An unreset synchronous read port allows block RAM inference. Valid hides
    // stale RAM data across reset; disabling this port holds a stalled beat.
    always @(posedge clk) begin
        if (read_enable) read_word <= payload_ram[read_address];
    end
    assign rx_data = rx_empty ? 8'd0 : read_word;

    reg [3:0] verdict;
    always @* begin
        if (dropping || (!active && queued == COUNT_BITS'(PACKET_SLOTS))) verdict = OVERFLOW;
        else if (!mac_frame_ok) verdict = FCS;
        else if (oversized || frame_bytes < 17'd60 ||
                 frame_bytes > (has_vlan ? 17'd1518 : 17'd1514)) verdict = LENGTH;
        else if (!configured) verdict = UNCONFIGURED;
        else if ((!has_vlan && outer_type != 16'h0800) ||
                 (has_vlan && inner_type != 16'h0800)) verdict = ETHERTYPE;
        else if ((has_vlan && (!tagged_enabled || vlan_tci[11:0] == 12'hfff ||
                            vlan_tci[11:0] != vlan_id)) ||
                 (!has_vlan && !untagged_enabled)) verdict = VLAN;
        else if (!(unicast_match || multicast_match)) verdict = DESTINATION;
        else if (ip_version_ihl != 8'h45 || ip_protocol != 8'd17 ||
                 ip_ttl == 0 || ip_flags[15]) verdict = IPV4;
        else if ((ip_flags & 16'h3fff) != 0) verdict = FRAGMENT;
        else if (fold(ip_sum) != 16'hffff) verdict = IP_CHECKSUM;
        else if (ip_length < 16'd28 || ip_length > 16'd1500 ||
                 frame_bytes < minimum_bytes || frame_bytes > maximum_bytes) verdict = LENGTH;
        else if (udp_port != media_port) verdict = PORT;
        else if (udp_length < 16'd8 || udp_length != ip_length - 16'd20) verdict = UDP_LENGTH;
        else if (udp_checksum != 0 && fold(checksum_total) != 16'hffff) verdict = UDP_CHECKSUM;
        else verdict = OK;
    end
    wire push = mac_valid && mac_ready && mac_last && !mac_abort && verdict == OK;
    assign mac_ready = !rst && !mac_abort; // Full queues drain/drop; no Ethernet PAUSE.
    assign cfg_ready = !rst && !active && !mac_valid && !mac_abort;

    generate
        if (PACKET_SLOTS < 2 || PACKET_SLOTS > 32) begin : bad_parameters
            TUNNEL_NET_UNSUPPORTED_PARAMETERS invalid_parameters();
        end
    endgenerate

    always @(posedge clk) begin
        if (rst) begin
            configured <= 0;
            unicast_enabled <= 0; multicast_enabled <= 0;
            untagged_enabled <= 0; tagged_enabled <= 0;
            local_mac <= 0; local_ip <= 0; group_ip <= 0; media_port <= 0; vlan_id <= 0;
            active <= 0; dropping <= 0; oversized <= 0; position <= 0;
            dest_mac <= 0; outer_type <= 0; inner_type <= 0; vlan_tci <= 0;
            ip_version_ihl <= 0; ip_dscp <= 0; ip_ttl <= 0; ip_protocol <= 0;
            ip_length <= 0; ip_flags <= 0; udp_port <= 0; udp_length <= 0; udp_checksum <= 0;
            ip_source <= 0; ip_destination <= 0; ip_sum <= 0; udp_sum <= 0;
            ip_high <= 0; udp_high <= 0;
            frame_path <= 0; frame_arrival <= 0; frame_id <= 0;
            write_slot <= 0; read_slot <= 0; queued <= 0; output_offset <= 0;
            rx_valid <= 0; rx_last <= 0; rx_frame_ok <= 0; rx_empty <= 0;
            rx_path <= 0; rx_arrival_ns <= 0; rx_packet_id <= 0; rx_dscp <= 0;
            accepted_count <= 0; rejected_count <= 0; overflow_count <= 0;
            reject_valid <= 0; reject_reason <= 0; reject_packet_id <= 0; cfg_error <= 0;
        end else begin
            cfg_error <= 0;
            reject_valid <= 0;
            if (cfg_valid && cfg_ready) begin
                if (cfg_media_port == 0 || cfg_local_mac == 0 || cfg_local_mac[40] ||
                    cfg_local_ip == 0 || cfg_local_ip == 32'hffffffff ||
                    cfg_local_ip[31:28] >= 4'he || cfg_vlan_id == 12'hfff ||
                    (!cfg_untagged && !cfg_tagged) ||
                    (cfg_multicast && cfg_group_ip[31:24] != 8'hef)) cfg_error <= 1;
                else begin
                    configured <= 1;
                    local_mac <= cfg_local_mac; local_ip <= cfg_local_ip;
                    media_port <= cfg_media_port; group_ip <= cfg_group_ip;
                    unicast_enabled <= cfg_unicast; multicast_enabled <= cfg_multicast;
                    untagged_enabled <= cfg_untagged; tagged_enabled <= cfg_tagged;
                    vlan_id <= cfg_vlan_id;
                end
            end

            case ({push, pop})
                2'b10: queued <= queued + 1'b1;
                2'b01: queued <= queued - 1'b1;
                default: begin end
            endcase
            if (!rx_valid && queued != 0) begin
                rx_valid <= 1;
                rx_empty <= slot_length[read_slot] == 0;
                rx_last <= slot_length[read_slot] <= 16'd1;
                rx_frame_ok <= 1;
                rx_path <= slot_path[read_slot]; rx_arrival_ns <= slot_arrival[read_slot];
                rx_packet_id <= slot_id[read_slot]; rx_dscp <= slot_dscp[read_slot];
                output_offset <= 0;
            end else if (rx_valid && rx_ready) begin
                if (rx_last) begin
                    rx_valid <= 0;
                    read_slot <= next_slot(read_slot);
                end else begin
                    output_offset <= output_offset + 1'b1;
                    rx_last <= {5'd0, output_offset} + 16'd2 == slot_length[read_slot];
                end
            end

            if (mac_abort) begin
                if (active) begin
                    rejected_count <= rejected_count + 1'b1;
                    reject_valid <= 1; reject_reason <= ABORT; reject_packet_id <= frame_id;
                end
                active <= 0; position <= 0; oversized <= 0; dropping <= 0;
                ip_sum <= 0; udp_sum <= 0;
            end else if (mac_valid && mac_ready) begin
                if (!active) begin
                    active <= 1;
                    dropping <= queued == COUNT_BITS'(PACKET_SLOTS);
                    oversized <= 0;
                    frame_path <= mac_path; frame_arrival <= mac_arrival_ns; frame_id <= mac_packet_id;
                    dest_mac <= {40'd0, mac_data};
                    outer_type <= 0; inner_type <= 0; vlan_tci <= 0;
                    ip_version_ihl <= 0; ip_dscp <= 0; ip_ttl <= 0; ip_protocol <= 0;
                    ip_length <= 0; ip_flags <= 0; udp_port <= 0; udp_length <= 0; udp_checksum <= 0;
                    ip_source <= 0; ip_destination <= 0; ip_sum <= 0; udp_sum <= 0;
                    ip_high <= 0; udp_high <= 0;
                end else begin
                    if (position < 11'd6) dest_mac <= {dest_mac[39:0], mac_data};
                    case (position)
                        11'd12, 11'd13: outer_type <= {outer_type[7:0], mac_data};
                        11'd14, 11'd15: if (has_vlan) vlan_tci <= {vlan_tci[3:0], mac_data};
                        11'd16, 11'd17: if (has_vlan) inner_type <= {inner_type[7:0], mac_data};
                        default: begin end
                    endcase
                    if (in_ip) begin
                        if (ip_offset[0]) ip_sum <= ip_sum + {16'd0, ip_high, mac_data};
                        else ip_high <= mac_data;
                        case (ip_offset)
                            11'd0: ip_version_ihl <= mac_data;
                            11'd1: ip_dscp <= mac_data[7:2];
                            11'd2, 11'd3: ip_length <= {ip_length[7:0], mac_data};
                            11'd6, 11'd7: ip_flags <= {ip_flags[7:0], mac_data};
                            11'd8: ip_ttl <= mac_data;
                            11'd9: ip_protocol <= mac_data;
                            11'd12, 11'd13, 11'd14, 11'd15: ip_source <= {ip_source[23:0], mac_data};
                            11'd16, 11'd17, 11'd18, 11'd19: ip_destination <= {ip_destination[23:0], mac_data};
                            default: begin end
                        endcase
                    end
                    if (in_udp) begin
                        udp_sum <= udp_sum_now;
                        if (!udp_offset[0]) udp_high <= mac_data;
                        case (udp_offset)
                            11'd2, 11'd3: udp_port <= {udp_port[7:0], mac_data};
                            11'd4, 11'd5: udp_length <= {udp_length[7:0], mac_data};
                            11'd6, 11'd7: udp_checksum <= {udp_checksum[7:0], mac_data};
                            default: begin end
                        endcase
                    end
                    if (!dropping && position >= udp_start + 11'd8 &&
                        payload_offset < 11'(PAYLOAD_BYTES) && {5'd0, udp_offset} < udp_length)
                        payload_ram[write_address] <= mac_data;
                end
                if (position == 11'd1518) oversized <= 1;
                else position <= position + 1'b1;
                if (mac_last) begin
                    active <= 0; position <= 0; dropping <= 0; oversized <= 0;
                    if (verdict == OK) begin
                        accepted_count <= accepted_count + 1'b1;
                        slot_length[write_slot] <= udp_length - 16'd8;
                        slot_path[write_slot] <= frame_path; slot_arrival[write_slot] <= frame_arrival;
                        slot_id[write_slot] <= frame_id; slot_dscp[write_slot] <= ip_dscp;
                        write_slot <= next_slot(write_slot);
                    end else begin
                        rejected_count <= rejected_count + 1'b1;
                        reject_valid <= 1; reject_reason <= verdict;
                        reject_packet_id <= active ? frame_id : mac_packet_id;
                        if (verdict == OVERFLOW) overflow_count <= overflow_count + 1'b1;
                    end
                end
            end
        end
    end
endmodule
