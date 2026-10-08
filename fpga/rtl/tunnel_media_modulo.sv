// Constant modulus with a narrow remainder datapath. A 64-bit '%' operator
// otherwise expands to a full-width divider in the Yosys XC7 flow.
module tunnel_media_modulo #(
    parameter integer MODULUS = 3,
    parameter integer BITS = $clog2(MODULUS)
) (
    input wire [63:0] value,
    output wire [BITS-1:0] remainder
);
    localparam integer FACTOR = MODULUS / 3;
    localparam integer FACTOR_SHIFT = (FACTOR > 0) ? $clog2(FACTOR) : 0;
    function automatic [BITS-1:0] constant_remainder(input [63:0] dividend);
        reg [BITS:0] partial;
        reg [63:0] shifted;
        reg [6:0] sums [1:63];
        reg [3:0] folded;
        reg [2:0] reduced;
        integer bit_index;
        begin
            if (MODULUS % 3 == 0 && FACTOR > 0 && (FACTOR & (FACTOR - 1)) == 0) begin
                // For 3*2^k, preserve the low k bits and reduce the upper
                // bits modulo 3. Since 4 mod 3 = 1, sum base-4 digits in a
                // balanced tree. Default builds avoid a 64-stage carry path.
                shifted = dividend >> FACTOR_SHIFT;
                for (bit_index = 0; bit_index < 32; bit_index = bit_index + 1)
                    sums[32 + bit_index] = {5'b0, shifted[2*bit_index +: 2]};
                for (bit_index = 31; bit_index > 0; bit_index = bit_index - 1)
                    sums[bit_index] = sums[2*bit_index] + sums[2*bit_index + 1];
                folded = {2'b0, sums[1][1:0]} + {2'b0, sums[1][3:2]} +
                         {2'b0, sums[1][5:4]} + {3'b0, sums[1][6]};
                reduced = {1'b0, folded[1:0]} + {1'b0, folded[3:2]};
                if (reduced >= 3) reduced = reduced - 3'd3;
                constant_remainder = BITS'((dividend & 64'(FACTOR - 1)) |
                                          (64'(reduced) << FACTOR_SHIFT));
            end else begin
                partial = 0;
                for (bit_index = 63; bit_index >= 0; bit_index = bit_index - 1) begin
                    partial = {partial[BITS-1:0], dividend[bit_index]};
                    if (partial >= (BITS+1)'(MODULUS)) partial = partial - (BITS+1)'(MODULUS);
                end
                constant_remainder = partial[BITS-1:0];
            end
        end
    endfunction
    assign remainder = constant_remainder(value);
endmodule
