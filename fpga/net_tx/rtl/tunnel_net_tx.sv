// Whole-datagram post-MAC transmitter. See ../README.md for ownership/flush.
module tunnel_net_tx #(
    parameter integer PACKET_SLOTS = 4
) (
    input wire clk, rst, clock_step,
    input wire cfg_valid,
    output wire cfg_ready,
    output reg cfg_error,
    input wire [47:0] cfg_src_mac, cfg_dst_mac,
    input wire [31:0] cfg_src_ip, cfg_dst_ip,
    input wire [15:0] cfg_src_port, cfg_dst_port,
    input wire [5:0] cfg_dscp,
    input wire cfg_multicast, cfg_resolved, cfg_udp_zero, cfg_tagged,
    input wire [15:0] cfg_vlan_tci,
    input wire cfg_path,
    input wire [31:0] cfg_epoch,
    input wire tx_valid,
    output wire tx_ready,
    input wire [7:0] tx_data,
    input wire tx_last, tx_empty, tx_abort,
    input wire [31:0] tx_packet_id,
    input wire [79:0] tx_time_ns,
    output wire mac_valid,
    input wire mac_ready,
    output reg [7:0] mac_data,
    output wire mac_last, mac_abort, mac_path,
    output wire [31:0] mac_packet_id, mac_epoch,
    output wire [79:0] mac_time_ns,
    output wire [10:0] mac_frame_length,
    output reg [31:0] accepted_count, rejected_count, sent_count,
    output wire reject_valid,
    output reg [2:0] reject_reason,
    output reg [31:0] reject_packet_id
);
    localparam integer SLOT_BITS = $clog2(PACKET_SLOTS);
    localparam integer COUNT_BITS = $clog2(PACKET_SLOTS + 1);
    localparam integer RAM_BYTES = PACKET_SLOTS * 1472;
    localparam integer ADDR_BITS = $clog2(RAM_BYTES);
    localparam [2:0] OK = 0, UNCONFIGURED = 1, OVERSIZE = 2, EMPTY = 3, ABORT = 4;
    function automatic [SLOT_BITS-1:0] next_slot(input [SLOT_BITS-1:0] slot);
        next_slot = slot == SLOT_BITS'(PACKET_SLOTS-1) ? {SLOT_BITS{1'b0}} : slot + 1'b1;
    endfunction
    function automatic [15:0] fold(input [31:0] value);
        reg [16:0] once;
        begin
            once = {1'b0, value[15:0]} + {1'b0, value[31:16]};
            fold = once[15:0] + {15'd0, once[16]};
        end
    endfunction
    generate
        if (PACKET_SLOTS < 2 || PACKET_SLOTS > 4) begin : bad_parameters
            TUNNEL_NET_TX_UNSUPPORTED_PARAMETERS invalid_parameters();
        end
    endgenerate

    reg configured, reject_pending;
    reg [47:0] src_mac, dst_mac;
    reg [31:0] src_ip, dst_ip, epoch;
    reg [15:0] src_port, dst_port, vlan_tci;
    reg [5:0] dscp;
    reg multicast, udp_zero, tag_enabled, path;
    wire [47:0] mapped_mac = {24'h01005e, 1'b0, cfg_dst_ip[22:0]};
    wire cfg_bad = cfg_src_mac == 0 || cfg_src_mac[40] || cfg_src_ip == 0 ||
        cfg_src_ip[31:28] >= 4'he || cfg_src_port == 0 || cfg_dst_port == 0 ||
        (cfg_tagged && (cfg_vlan_tci[11:0] == 0 || cfg_vlan_tci[11:0] == 12'hfff)) ||
        (cfg_multicast ? (cfg_dst_ip[31:24] != 8'hef || cfg_dst_mac != mapped_mac) :
            (!cfg_resolved || cfg_dst_mac == 0 || cfg_dst_mac[40] || cfg_dst_ip == 0 ||
             cfg_dst_ip[31:28] >= 4'he));
    wire flush = rst || clock_step;
    assign cfg_ready = !flush;
    assign reject_valid = !flush && reject_pending;

    reg [47:0] slot_src_mac [0:PACKET_SLOTS-1], slot_dst_mac [0:PACKET_SLOTS-1];
    reg [31:0] slot_src_ip [0:PACKET_SLOTS-1], slot_dst_ip [0:PACKET_SLOTS-1];
    reg [15:0] slot_src_port [0:PACKET_SLOTS-1], slot_dst_port [0:PACKET_SLOTS-1];
    reg [15:0] slot_vlan [0:PACKET_SLOTS-1];
    reg [5:0] slot_dscp [0:PACKET_SLOTS-1];
    reg slot_multicast [0:PACKET_SLOTS-1], slot_zero [0:PACKET_SLOTS-1];
    reg slot_tagged [0:PACKET_SLOTS-1], slot_path [0:PACKET_SLOTS-1];
    reg [31:0] slot_id [0:PACKET_SLOTS-1], slot_epoch [0:PACKET_SLOTS-1];
    reg [79:0] slot_time [0:PACKET_SLOTS-1];
    reg [10:0] slot_length [0:PACKET_SLOTS-1];
    reg [15:0] slot_ip_checksum [0:PACKET_SLOTS-1], slot_udp_checksum [0:PACKET_SLOTS-1];
    reg [7:0] payload_ram [0:RAM_BYTES-1];
    reg [7:0] read_data;
    reg [SLOT_BITS-1:0] write_slot, read_slot;
    reg [COUNT_BITS-1:0] queued;
    reg active, output_active;
    reg [10:0] input_length, output_offset;
    reg [2:0] input_reason;
    reg [31:0] payload_sum;
    wire pop = mac_valid && mac_ready && mac_last;
    assign tx_ready = !flush && !tx_abort && (active || queued < COUNT_BITS'(PACKET_SLOTS));
    wire take = tx_valid && tx_ready;
    wire [10:0] before_length = active ? input_length : 11'd0;
    wire [10:0] final_length = before_length + 11'(!tx_empty && before_length < 11'd1473);
    wire [2:0] reason = (active ? input_reason : (configured ? OK : UNCONFIGURED)) != OK ?
        (active ? input_reason : UNCONFIGURED) :
        (tx_empty && (active || !tx_last) ? EMPTY : (final_length > 11'd1472 ? OVERSIZE : OK));
    wire push = take && tx_last && reason == OK;
    wire [31:0] final_payload_sum = (active ? payload_sum : 32'd0) +
        (tx_empty || before_length >= 11'd1472 ? 32'd0 :
         (before_length[0] ? {24'd0, tx_data} : {16'd0, tx_data, 8'd0}));
    wire [31:0] checksum_src_ip = active ? slot_src_ip[write_slot] : src_ip;
    wire [31:0] checksum_dst_ip = active ? slot_dst_ip[write_slot] : dst_ip;
    wire [15:0] checksum_src_port = active ? slot_src_port[write_slot] : src_port;
    wire [15:0] checksum_dst_port = active ? slot_dst_port[write_slot] : dst_port;
    wire [5:0] checksum_dscp = active ? slot_dscp[write_slot] : dscp;
    wire checksum_multicast = active ? slot_multicast[write_slot] : multicast;
    wire checksum_zero = active ? slot_zero[write_slot] : udp_zero;
    wire [31:0] packet_id = active ? slot_id[write_slot] : tx_packet_id;
    wire [15:0] ip_length = 16'(final_length) + 16'd28;
    wire [15:0] udp_length = 16'(final_length) + 16'd8;
    wire [31:0] address_sum = 32'(checksum_src_ip[31:16]) + 32'(checksum_src_ip[15:0]) +
        32'(checksum_dst_ip[31:16]) + 32'(checksum_dst_ip[15:0]);
    wire [15:0] ip_checksum = ~fold(address_sum + 32'({8'h45, checksum_dscp, 2'b00}) +
        32'(ip_length) + 32'(packet_id[15:0]) + 32'h4000 +
        (checksum_multicast ? 32'h0111 : 32'h4011));
    wire [15:0] udp_checksum = ~fold(final_payload_sum + address_sum + 32'd17 +
        32'(checksum_src_port) + 32'(checksum_dst_port) + 2 * 32'(udp_length));

    wire [10:0] header_length = slot_tagged[read_slot] ? 11'd46 : 11'd42;
    wire [10:0] raw_frame_length = header_length + slot_length[read_slot];
    assign mac_frame_length = raw_frame_length < 11'd60 ? 11'd60 : raw_frame_length;
    assign mac_valid = !flush && output_active;
    assign mac_abort = flush && output_active;
    assign mac_last = output_offset + 11'd1 == mac_frame_length;
    assign mac_path = slot_path[read_slot];
    assign mac_packet_id = slot_id[read_slot];
    assign mac_epoch = slot_epoch[read_slot];
    assign mac_time_ns = slot_time[read_slot];
    wire [10:0] ip_offset = output_offset - (slot_tagged[read_slot] ? 11'd18 : 11'd14);
    wire [15:0] output_ip_length = 16'(slot_length[read_slot]) + 16'd28;
    wire [15:0] output_udp_length = 16'(slot_length[read_slot]) + 16'd8;
    always @* begin
        mac_data = 0;
        if (output_offset < 11'd6)
            mac_data = 8'(slot_dst_mac[read_slot] >> ((5 - output_offset) * 8));
        else if (output_offset < 11'd12)
            mac_data = 8'(slot_src_mac[read_slot] >> ((11 - output_offset) * 8));
        else if (output_offset == 11'd12) mac_data = slot_tagged[read_slot] ? 8'h81 : 8'h08;
        else if (output_offset == 11'd13) mac_data = 0;
        else if (slot_tagged[read_slot] && output_offset < 11'd18) begin
            case (output_offset)
                14: mac_data = slot_vlan[read_slot][15:8];
                15: mac_data = slot_vlan[read_slot][7:0];
                16: mac_data = 8'h08;
                default: mac_data = 0;
            endcase
        end else if (output_offset < header_length) begin
            case (ip_offset)
                0: mac_data = 8'h45;
                1: mac_data = {slot_dscp[read_slot], 2'b00};
                2: mac_data = output_ip_length[15:8];
                3: mac_data = output_ip_length[7:0];
                4: mac_data = slot_id[read_slot][15:8];
                5: mac_data = slot_id[read_slot][7:0];
                6: mac_data = 8'h40;
                7: mac_data = 0;
                8: mac_data = slot_multicast[read_slot] ? 8'd1 : 8'd64;
                9: mac_data = 8'd17;
                10: mac_data = slot_ip_checksum[read_slot][15:8];
                11: mac_data = slot_ip_checksum[read_slot][7:0];
                12,13,14,15: mac_data = 8'(slot_src_ip[read_slot] >> ((15 - ip_offset) * 8));
                16,17,18,19: mac_data = 8'(slot_dst_ip[read_slot] >> ((19 - ip_offset) * 8));
                20: mac_data = slot_src_port[read_slot][15:8];
                21: mac_data = slot_src_port[read_slot][7:0];
                22: mac_data = slot_dst_port[read_slot][15:8];
                23: mac_data = slot_dst_port[read_slot][7:0];
                24: mac_data = output_udp_length[15:8];
                25: mac_data = output_udp_length[7:0];
                26: mac_data = slot_udp_checksum[read_slot][15:8];
                27: mac_data = slot_udp_checksum[read_slot][7:0];
                default: mac_data = 0;
            endcase
        end else if (output_offset < raw_frame_length) mac_data = read_data;
    end
    wire [10:0] next_offset = output_offset + 11'd1;
    wire read_enable = mac_valid && mac_ready && next_offset >= header_length && next_offset < raw_frame_length;
    wire [ADDR_BITS-1:0] read_address = ADDR_BITS'(32'(read_slot) * 1472 + 32'(next_offset - header_length));
    wire [ADDR_BITS-1:0] write_address = ADDR_BITS'(32'(write_slot) * 1472 + 32'(before_length));
    // A clocked 1R/1W payload RAM. A header transfer prefetches payload byte 0.
    always @(posedge clk) begin
        if (take && !tx_empty && before_length < 11'd1472)
            payload_ram[write_address] <= tx_data;
        if (read_enable) read_data <= payload_ram[read_address];
    end

    `ifdef VERILATOR
    always @(posedge clk) begin
        if (!flush) begin
            assert (32'(queued) <= PACKET_SLOTS);
            assert (!active || queued < COUNT_BITS'(PACKET_SLOTS));
            assert (32'(write_slot) < PACKET_SLOTS);
            assert (32'(read_slot) < PACKET_SLOTS);
        end
    end
    `endif

    always @(posedge clk) begin
        if (rst) begin
            configured <= 0;
            src_mac <= 0; dst_mac <= 0; src_ip <= 0; dst_ip <= 0;
            src_port <= 0; dst_port <= 0; dscp <= 6'd34;
            multicast <= 0; udp_zero <= 0; tag_enabled <= 0; vlan_tci <= 0; path <= 0; epoch <= 0;
            accepted_count <= 0; rejected_count <= 0; sent_count <= 0;
        end else if (!clock_step) begin
            if (cfg_valid && cfg_ready && !cfg_bad) begin
                configured <= 1;
                src_mac <= cfg_src_mac; dst_mac <= cfg_dst_mac; src_ip <= cfg_src_ip; dst_ip <= cfg_dst_ip;
                src_port <= cfg_src_port; dst_port <= cfg_dst_port; dscp <= cfg_dscp;
                multicast <= cfg_multicast; udp_zero <= cfg_udp_zero; tag_enabled <= cfg_tagged;
                vlan_tci <= cfg_vlan_tci; path <= cfg_path; epoch <= cfg_epoch;
            end
            if (push) accepted_count <= accepted_count + 1'b1;
            if (pop) sent_count <= sent_count + 1'b1;
            if ((take && tx_last && reason != OK) || (tx_abort && active))
                rejected_count <= rejected_count + 1'b1;
        end
        if (flush) begin
            cfg_error <= 0; reject_pending <= 0; reject_reason <= 0; reject_packet_id <= 0;
            active <= 0; output_active <= 0; input_length <= 0; output_offset <= 0;
            payload_sum <= 0; input_reason <= OK; write_slot <= 0; read_slot <= 0; queued <= 0;
        end else begin
            cfg_error <= cfg_valid && cfg_ready && cfg_bad;
            reject_pending <= 0;
            case ({push, pop})
                2'b10: queued <= queued + 1'b1;
                2'b01: queued <= queued - 1'b1;
                default: begin end
            endcase
            if (!output_active && queued != 0) begin
                output_active <= 1;
                output_offset <= 0;
            end else if (mac_valid && mac_ready) begin
                if (mac_last) begin
                    output_active <= 0;
                    read_slot <= next_slot(read_slot);
                end else output_offset <= output_offset + 1'b1;
            end
            if (tx_abort) begin
                if (active) begin
                    reject_pending <= 1; reject_reason <= ABORT; reject_packet_id <= slot_id[write_slot];
                end
                active <= 0; input_length <= 0; payload_sum <= 0; input_reason <= OK;
            end else if (take) begin
                if (!active) begin
                    slot_src_mac[write_slot] <= src_mac; slot_dst_mac[write_slot] <= dst_mac;
                    slot_src_ip[write_slot] <= src_ip; slot_dst_ip[write_slot] <= dst_ip;
                    slot_src_port[write_slot] <= src_port; slot_dst_port[write_slot] <= dst_port;
                    slot_dscp[write_slot] <= dscp; slot_multicast[write_slot] <= multicast;
                    slot_zero[write_slot] <= udp_zero; slot_tagged[write_slot] <= tag_enabled;
                    slot_vlan[write_slot] <= vlan_tci; slot_path[write_slot] <= path;
                    slot_epoch[write_slot] <= epoch; slot_id[write_slot] <= tx_packet_id;
                    slot_time[write_slot] <= tx_time_ns;
                end
                active <= !tx_last;
                input_length <= tx_last ? 11'd0 : final_length;
                payload_sum <= tx_last ? 32'd0 : final_payload_sum;
                input_reason <= tx_last ? OK : reason;
                if (tx_last) begin
                    if (reason != OK) begin
                        reject_pending <= 1; reject_reason <= reason; reject_packet_id <= packet_id;
                    end else begin
                        slot_length[write_slot] <= final_length;
                        slot_ip_checksum[write_slot] <= ip_checksum;
                        slot_udp_checksum[write_slot] <= checksum_zero ? 16'd0 :
                            (udp_checksum == 0 ? 16'hffff : udp_checksum);
                        write_slot <= next_slot(write_slot);
                    end
                end
            end
        end
    end
endmodule
