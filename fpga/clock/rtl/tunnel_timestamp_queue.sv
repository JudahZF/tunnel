// Same-clock ready/valid queue. A physical capture that cannot wait reports
// a lost event separately through dropped; stalled valid is not a lost event.
module tunnel_timestamp_queue #(
    parameter integer WIDTH = 374,
    parameter integer DEPTH = 4
) (
    input wire clk, rst, flush, enabled,
    input wire in_valid, dropped,
    output wire in_ready,
    input wire [WIDTH-1:0] in_data,
    output wire out_valid,
    input wire out_ready,
    output wire [WIDTH-1:0] out_data,
    output reg [31:0] level, overflow_count, flushed_count,
    output reg overflow
);
    localparam integer PTR_BITS = (DEPTH < 2) ? 1 : $clog2(DEPTH);
    reg [WIDTH-1:0] memory [0:DEPTH-1];
    reg [PTR_BITS-1:0] read_ptr, write_ptr;
    wire pop = out_valid && out_ready;
    wire push = in_valid && in_ready;
    assign out_valid = !rst && !flush && level != 0;
    assign in_ready = !rst && !flush && enabled && (level < 32'(DEPTH) || pop);
    assign out_data = memory[read_ptr];

    function automatic [PTR_BITS-1:0] advance(input [PTR_BITS-1:0] ptr);
        advance = ptr == PTR_BITS'(DEPTH-1) ? {PTR_BITS{1'b0}} : ptr + 1'b1;
    endfunction
    function automatic [31:0] saturating_add(input [31:0] a, b);
        reg [32:0] sum;
        begin
            sum = {1'b0, a} + {1'b0, b};
            saturating_add = sum[32] ? 32'hffffffff : sum[31:0];
        end
    endfunction
    initial begin
        if (DEPTH < 1 || WIDTH < 1) $fatal(1, "invalid timestamp queue parameters");
    end
    always @(posedge clk) begin
        if (rst) begin
            read_ptr <= 0;
            write_ptr <= 0;
            level <= 0;
            overflow <= 0;
            overflow_count <= 0;
            flushed_count <= 0;
        end else begin
            if (dropped) begin
                overflow <= 1;
                overflow_count <= saturating_add(overflow_count, 32'd1);
            end
            if (flush) begin
                read_ptr <= 0;
                write_ptr <= 0;
                flushed_count <= saturating_add(flushed_count, level);
                level <= 0;
            end else begin
                case ({push, pop})
                    2'b10: level <= level + 1'b1;
                    2'b01: level <= level - 1'b1;
                    default: begin end
                endcase
                if (push) begin
                    memory[write_ptr] <= in_data;
                    write_ptr <= advance(write_ptr);
                end
                if (pop) read_ptr <= advance(read_ptr);
            end
        end
    end
endmodule
