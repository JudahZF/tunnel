// Dual-clock FIFO: Gray-code pointers, two-flop synchronizers, distributed RAM.
// wrst asserts asynchronously and releases synchronously to wclk; rrst is
// synchronous to rclk. The writer must not write when wfree is zero.
// The read side has no backpressure: each entry is registered into rdata and
// presented with rvalid for exactly one rclk cycle. The RAM-to-rdata register
// path is the only data crossing; the Gray protocol keeps that entry stable
// for at least two rclk edges before it is registered.
// An entry written at wclk edge W into an empty FIFO is presented after the
// third rclk edge strictly after W (two synchronizer edges, one read edge).
module tunnel_mac_cdc_fifo #(
    parameter integer WIDTH = 10,
    parameter integer ADDR_BITS = 4
) (
    input wire wclk, wrst, write,
    input wire [WIDTH-1:0] wdata,
    output wire [ADDR_BITS:0] wfree,
    input wire rclk, rrst,
    output reg rvalid,
    output reg [WIDTH-1:0] rdata
);
    localparam integer DEPTH = 1 << ADDR_BITS;
    function automatic [ADDR_BITS:0] to_gray(input [ADDR_BITS:0] value);
        to_gray = value ^ (value >> 1);
    endfunction
    function automatic [ADDR_BITS:0] from_gray(input [ADDR_BITS:0] value);
        integer i;
        begin
            from_gray[ADDR_BITS] = value[ADDR_BITS];
            for (i = ADDR_BITS - 1; i >= 0; i = i - 1)
                from_gray[i] = from_gray[i + 1] ^ value[i];
        end
    endfunction

    reg [WIDTH-1:0] memory [0:DEPTH-1];
    reg [ADDR_BITS:0] write_bin, write_gray, read_bin, read_gray;
    (* ASYNC_REG = "TRUE" *) reg [ADDR_BITS:0] read_gray_w1, read_gray_w2;
    (* ASYNC_REG = "TRUE" *) reg [ADDR_BITS:0] write_gray_r1, write_gray_r2;
    wire [ADDR_BITS:0] next_write = write_bin + 1'b1;
    wire [ADDR_BITS:0] next_read = read_bin + 1'b1;
    wire available = read_gray != write_gray_r2;
    assign wfree = (ADDR_BITS+1)'(DEPTH) - (write_bin - from_gray(read_gray_w2));

    always @(posedge wclk) begin
        if (write) memory[write_bin[ADDR_BITS-1:0]] <= wdata;
    end
    always @(posedge wclk or posedge wrst) begin
        if (wrst) begin
            write_bin <= 0; write_gray <= 0; read_gray_w1 <= 0; read_gray_w2 <= 0;
        end else begin
            read_gray_w1 <= read_gray;
            read_gray_w2 <= read_gray_w1;
            if (write) begin
                write_bin <= next_write;
                write_gray <= to_gray(next_write);
            end
        end
    end
    always @(posedge rclk) begin
        if (available) rdata <= memory[read_bin[ADDR_BITS-1:0]];
    end
    always @(posedge rclk) begin
        if (rrst) begin
            read_bin <= 0; read_gray <= 0; write_gray_r1 <= 0; write_gray_r2 <= 0; rvalid <= 0;
        end else begin
            write_gray_r1 <= write_gray;
            write_gray_r2 <= write_gray_r1;
            rvalid <= available;
            if (available) begin
                read_bin <= next_read;
                read_gray <= to_gray(next_read);
            end
        end
    end
    `ifdef VERILATOR
    always @(posedge wclk) begin
        if (write) assert (wfree != 0);
    end
    `endif
endmodule
