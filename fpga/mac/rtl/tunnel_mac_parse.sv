// Streaming classifier for one Ethernet frame. Byte 0 is the destination MAC;
// there is no preamble or FCS. One optional 0x8100 tag is understood.
// Both classes need IPv4 version/IHL 0x45, protocol UDP and no fragment
// (MF and fragment offset zero):
//   media     UDP destination port == the media port latched at byte 0,
//             final after the UDP destination port (byte 37, or 41 tagged);
//   ptp_event UDP destination port 319 (spec 02 section 4), versionPTP 2,
//             messageType 0..3 (Sync, Delay_Req, Pdelay_Req, Pdelay_Resp),
//             final after sequenceId (byte 73, or 77 tagged).
// Outputs are registered and stay valid after the last byte until the next
// frame starts.
module tunnel_mac_parse (
    input wire clk, rst,
    input wire valid, start,
    input wire [7:0] data,
    input wire media_enable,
    input wire [15:0] media_port,
    output wire decided, media, ptp_event,
    output reg [3:0] ptp_type,
    output reg [15:0] ptp_sequence,
    output reg [79:0] ptp_identity
);
    reg [10:0] position;
    reg [15:0] outer_type, inner_type, fragment, port, frame_media_port;
    reg [7:0] version_ihl, protocol;
    reg [3:0] ptp_version;
    reg frame_media_enable;

    wire [10:0] index = start ? 11'd0 : position;
    wire vlan_tagged = outer_type == 16'h8100;
    wire [10:0] ip_start = vlan_tagged ? 11'd18 : 11'd14;
    wire [10:0] offset = index - ip_start;
    wire ipv4_udp = (vlan_tagged ? inner_type : outer_type) == 16'h0800 &&
        version_ihl == 8'h45 && protocol == 8'd17 && (fragment & 16'h3fff) == 0;
    assign decided = position >= ip_start + 11'd24;
    assign media = decided && frame_media_enable && ipv4_udp && port == frame_media_port;
    assign ptp_event = position >= ip_start + 11'd60 && ipv4_udp && port == 16'd319 &&
        ptp_type <= 4'd3 && ptp_version == 4'd2;

    always @(posedge clk) begin
        if (rst) begin
            position <= 0;
            outer_type <= 0; inner_type <= 0; fragment <= 0; port <= 0;
            version_ihl <= 0; protocol <= 0; ptp_version <= 0;
            ptp_type <= 0; ptp_sequence <= 0; ptp_identity <= 0;
            frame_media_port <= 0; frame_media_enable <= 0;
        end else if (valid) begin
            if (start) begin
                outer_type <= 0; inner_type <= 0; fragment <= 0; port <= 0;
                version_ihl <= 0; protocol <= 0; ptp_version <= 0;
                ptp_type <= 0; ptp_sequence <= 0; ptp_identity <= 0;
                frame_media_port <= media_port; frame_media_enable <= media_enable;
            end
            position <= index == 11'h7ff ? index : index + 1'b1;
            case (index)
                11'd12: outer_type[15:8] <= data;
                11'd13: outer_type[7:0] <= data;
                11'd16: if (vlan_tagged) inner_type[15:8] <= data;
                11'd17: if (vlan_tagged) inner_type[7:0] <= data;
                default: begin end
            endcase
            if (index >= 11'd14) begin
                case (offset)
                    11'd0: version_ihl <= data;
                    11'd6: fragment[15:8] <= data;
                    11'd7: fragment[7:0] <= data;
                    11'd9: protocol <= data;
                    11'd22: port[15:8] <= data;
                    11'd23: port[7:0] <= data;
                    11'd28: ptp_type <= data[3:0];
                    11'd29: ptp_version <= data[3:0];
                    11'd58: ptp_sequence[15:8] <= data;
                    11'd59: ptp_sequence[7:0] <= data;
                    default: if (offset >= 11'd48 && offset <= 11'd57)
                        ptp_identity <= {ptp_identity[71:0], data};
                endcase
            end
        end
    end
endmodule
