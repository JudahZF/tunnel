// IEEE 802.3 CRC-32, reflected form (polynomial 0xedb88320), one byte per use.
// Start at 0xffffffff. Transmit ~crc least significant byte first. A receiver
// that also runs the received FCS through this function ends at 0xdebb20e3.
module tunnel_mac_crc (
    input wire [31:0] crc_in,
    input wire [7:0] data,
    output reg [31:0] crc_out
);
    integer bit_index;
    always @* begin
        crc_out = crc_in;
        for (bit_index = 0; bit_index < 8; bit_index = bit_index + 1)
            crc_out = {1'b0, crc_out[31:1]} ^
                ((crc_out[0] ^ data[bit_index]) ? 32'hedb88320 : 32'd0);
    end
endmodule
