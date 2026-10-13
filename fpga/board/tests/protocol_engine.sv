// Protocol-only core double. Never package or synthesize this file.
// The module intentionally replaces the real core only in the protocol test build.
/* verilator lint_off DECLFILENAME */
module tunnel_media_engine #(
    /* verilator lint_off UNUSEDPARAM */
    parameter integer CHANNELS=2, PACKET_SAMPLES=3, LATENCY_SAMPLES=16,
    RATE_HZ=96000, RING_SLOTS=16
    /* verilator lint_on UNUSEDPARAM */
)(
    input logic clk, rst, clock_step, time_valid,
    // Only validity controls stalls in this double; no media scheduler is implemented.
    /* verilator lint_off UNUSEDSIGNAL */
    input logic [79:0] now_ns,
    /* verilator lint_on UNUSEDSIGNAL */
    input logic cfg_valid, output logic cfg_ready, cfg_error,
    input logic [31:0] cfg_flow_id, input logic [15:0] cfg_generation,
    input logic [63:0] cfg_activate,
    input logic rx_valid, output logic rx_ready, input logic [7:0] rx_data,
    input logic rx_last, rx_path, rx_frame_ok, rx_empty, input logic [79:0] rx_arrival_ns,
    input logic present_valid, output logic present_ready, input logic [63:0] present_time,
    output logic sample_valid, input logic sample_ready,
    output logic signed [23:0] sample_data, output logic [15:0] sample_channel,
    output logic [63:0] sample_time, output logic sample_last, sample_missing,
    input logic tx_sample_valid, output logic tx_sample_ready,
    input logic signed [23:0] tx_sample_data, input logic [15:0] tx_sample_channel,
    input logic [63:0] tx_sample_time, input logic tx_sample_last,
    output logic tx_valid, input logic tx_ready, output logic [7:0] tx_data,
    output logic tx_last,
    output logic [31:0] received_count, duplicate_count, late_count, lost_count,
    invalid_count, unknown_flow_count, wrong_generation_count, path_mismatch_count,
    tx_error_count
);
    assign cfg_ready = time_valid;
    assign cfg_error = 0;
    assign rx_ready = time_valid && tx_ready;
    assign present_ready = time_valid;
    assign tx_sample_ready = time_valid && sample_ready;
    assign sample_valid = time_valid && tx_sample_valid;
    assign sample_data = tx_sample_data;
    assign sample_channel = tx_sample_channel;
    assign sample_time = tx_sample_time;
    assign sample_last = tx_sample_last;
    assign sample_missing = 0;
    assign tx_valid = time_valid && rx_valid;
    assign tx_data = rx_data;
    assign tx_last = rx_last;
    assign duplicate_count = 0;
    assign late_count = 0;
    assign lost_count = 0;
    assign invalid_count = 0;
    assign unknown_flow_count = 0;
    assign wrong_generation_count = 0;
    assign path_mismatch_count = 0;
    assign tx_error_count = 0;
    logic packet_open;
    logic [82:0] packet_metadata;
    always_ff @(posedge clk) begin
        if (rst || clock_step) begin packet_open <= 0; packet_metadata <= 0; end
        else if (rx_valid && rx_ready) begin
            if (packet_open) assert ({rx_path,rx_frame_ok,rx_empty,rx_arrival_ns} == packet_metadata)
                else $fatal(1,"packet metadata changed between bytes");
            else packet_metadata <= {rx_path,rx_frame_ok,rx_empty,rx_arrival_ns};
            packet_open <= !rx_last;
        end
    end
    always_ff @(posedge clk) begin
        if (rst) received_count <= 0;
        else if (rx_valid && rx_ready && rx_last) received_count <= received_count + 1;
    end
    // Directly check the wrapper/core contract while the core is blocked.
    assert property (@(posedge clk) disable iff (rst)
        cfg_valid && !cfg_ready |=> cfg_valid && $stable({cfg_flow_id,cfg_generation,cfg_activate}));
    assert property (@(posedge clk) disable iff (rst)
        rx_valid && !rx_ready |=> rx_valid && $stable({rx_data,rx_last,rx_path,rx_frame_ok,rx_empty,rx_arrival_ns}));
    assert property (@(posedge clk) disable iff (rst)
        present_valid && !present_ready |=> present_valid && $stable(present_time));
    assert property (@(posedge clk) disable iff (rst)
        tx_sample_valid && !tx_sample_ready |=> tx_sample_valid &&
        $stable({tx_sample_data,tx_sample_channel,tx_sample_time,tx_sample_last}));
endmodule
