// One independent read and write response; clients decode a 4-KiB aperture.
module tunnel_test_axil (
    input wire clk, aresetn,
    input wire [11:0] s_axi_awaddr,
    input wire [2:0] s_axi_awprot,
    input wire s_axi_awvalid,
    output wire s_axi_awready,
    input wire [31:0] s_axi_wdata,
    input wire [3:0] s_axi_wstrb,
    input wire s_axi_wvalid,
    output wire s_axi_wready,
    output reg [1:0] s_axi_bresp,
    output reg s_axi_bvalid,
    input wire s_axi_bready,
    input wire [11:0] s_axi_araddr,
    input wire [2:0] s_axi_arprot,
    input wire s_axi_arvalid,
    output wire s_axi_arready,
    output reg [31:0] s_axi_rdata,
    output reg [1:0] s_axi_rresp,
    output reg s_axi_rvalid,
    input wire s_axi_rready,
    output wire wr_valid,
    output wire [9:0] wr_index,
    output wire [31:0] wr_data,
    output wire [3:0] wr_strb,
    input wire wr_error,
    output wire [9:0] rd_index,
    input wire [31:0] rd_data,
    input wire rd_error
);
    reg aw_pending, w_pending;
    reg [11:0] awaddr;
    reg [31:0] wdata;
    reg [3:0] wstrb;
    // AXI PROT is accepted; PS/interconnect access control is external.
    wire unused_prot = &{1'b0, s_axi_awprot, s_axi_arprot};
    assign s_axi_awready = aresetn && !aw_pending && !s_axi_bvalid;
    assign s_axi_wready = aresetn && !w_pending && !s_axi_bvalid;
    assign s_axi_arready = aresetn && !s_axi_rvalid;
    assign wr_valid = aresetn && aw_pending && w_pending && !s_axi_bvalid && awaddr[1:0] == 0;
    assign wr_index = awaddr[11:2];
    assign wr_data = wdata;
    assign wr_strb = wstrb;
    assign rd_index = s_axi_araddr[11:2];

    always @(posedge clk) begin
        if (!aresetn) begin
            aw_pending <= 0;
            w_pending <= 0;
            awaddr <= 0;
            wdata <= 0;
            wstrb <= 0;
            s_axi_bresp <= 0;
            s_axi_bvalid <= 0;
            s_axi_rdata <= 0;
            s_axi_rresp <= 0;
            s_axi_rvalid <= 0;
        end else begin
            if (s_axi_awvalid && s_axi_awready) begin
                aw_pending <= 1;
                awaddr <= s_axi_awaddr;
            end
            if (s_axi_wvalid && s_axi_wready) begin
                w_pending <= 1;
                wdata <= s_axi_wdata;
                wstrb <= s_axi_wstrb;
            end
            if (s_axi_bvalid && s_axi_bready) s_axi_bvalid <= 0;
            if (aw_pending && w_pending && !s_axi_bvalid) begin
                aw_pending <= 0;
                w_pending <= 0;
                s_axi_bvalid <= 1;
                s_axi_bresp <= awaddr[1:0] != 0 || wr_error ? 2'b10 : 2'b00;
            end
            if (s_axi_rvalid && s_axi_rready) s_axi_rvalid <= 0;
            if (s_axi_arvalid && s_axi_arready) begin
                s_axi_rvalid <= 1;
                s_axi_rresp <= s_axi_araddr[1:0] != 0 || rd_error ? 2'b10 : 2'b00;
                s_axi_rdata <= s_axi_araddr[1:0] != 0 || rd_error ? 32'd0 : rd_data;
            end
        end
    end
endmodule
