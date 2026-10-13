`timescale 1ns/1ps
module reset_tb;
  logic clk = 0;
  always #20 clk = ~clk;
  logic ps_reset_n = 0;
  logic locked = 0;
  logic debug_reset = 0;
  wire peripheral_n, interconnect_n, peripheral, bus_reset, mb_reset;
  wire old_peripheral_n, old_interconnect_n;
  wire [`RESET_SINKS-1:0] routed_reset_n = {`RESET_SINKS{peripheral_n}};

  system_reset_0 dut (
    .slowest_sync_clk(clk), .ext_reset_in(ps_reset_n),
    .aux_reset_in(`AUX_IDLE), .mb_debug_sys_rst(debug_reset), .dcm_locked(locked),
    .mb_reset(mb_reset), .bus_struct_reset(bus_reset), .peripheral_reset(peripheral),
    .interconnect_aresetn(interconnect_n), .peripheral_aresetn(peripheral_n)
  );
  // The old emitted wrapper uses the same vendor implementation and low tie.
  system_reset_old_aux old_configuration (
    .slowest_sync_clk(clk), .ext_reset_in(ps_reset_n),
    .aux_reset_in(1'b0), .mb_debug_sys_rst(debug_reset), .dcm_locked(locked),
    .mb_reset(), .bus_struct_reset(), .peripheral_reset(),
    .interconnect_aresetn(old_interconnect_n), .peripheral_aresetn(old_peripheral_n)
  );

  time last_rising_edge = 0;
  always @(posedge clk) last_rising_edge = $time;
  always @(posedge peripheral_n or posedge interconnect_n) begin
    if ($time > 40 && $time != last_rising_edge)
      $fatal(1, "reset release is not synchronized to FCLK0");
  end

  task automatic cycles(input int count);
    repeat (count) begin @(posedge clk); #1; end
  endtask
  task automatic held_reset(input string reason);
    if (peripheral_n !== 0 || interconnect_n !== 0 || peripheral !== 1 ||
        bus_reset !== 1 || mb_reset !== 1 || routed_reset_n !== '0)
      $fatal(1, "%s did not hold the reset outputs and all routed sinks", reason);
  endtask
  task automatic release_reset(input string reason);
    int elapsed = 0;
    while ((peripheral_n !== 1 || interconnect_n !== 1 || mb_reset !== 0) && elapsed < 128) begin
      cycles(1);
      elapsed++;
    end
    if (elapsed == 128 || elapsed < 2 || peripheral !== 0 || bus_reset !== 0 || routed_reset_n !== '1)
      $fatal(1, "%s failed bounded synchronized release (cycles=%0d)", reason, elapsed);
    cycles(16);
    if (peripheral_n !== 1 || interconnect_n !== 1 || routed_reset_n !== '1)
      $fatal(1, "%s reset release was not stable", reason);
    $display("PASS %s release cycles=%0d sinks=%0d", reason, elapsed, `RESET_SINKS);
  endtask

  initial begin
    cycles(64);
    held_reset("power-on / PS reset / lock absent");
    @(negedge clk); ps_reset_n = 1;
    cycles(32);
    held_reset("lock absent with PS released");
    @(negedge clk); locked = 1;
    release_reset("boot lock");
    cycles(256);
    if (old_peripheral_n !== 0 || old_interconnect_n !== 0)
      $fatal(1, "old active-low aux tied zero mutant was not detected");
    $display("PASS old active-low aux tied zero remains stuck in reset");
    @(negedge clk); ps_reset_n = 0;
    cycles(32);
    held_reset("PS FCLK_RESET0_N assertion");
    cycles(16);
    held_reset("PS FCLK_RESET0_N held");
    @(negedge clk); ps_reset_n = 1;
    release_reset("PS reset");
    @(negedge clk); locked = 0;
    cycles(32);
    held_reset("lock loss");
    @(negedge clk); locked = 1;
    release_reset("lock return");
    @(negedge clk); debug_reset = 1;
    cycles(32);
    held_reset("debug reset");
    @(negedge clk); debug_reset = 0;
    release_reset("debug reset");
    $display("PASS vendor reset network: boot, PS assert/release, lock loss/return, debug, old aux mutant");
    $finish;
  end
  initial begin
    #100000;
    $fatal(1, "reset regression exceeded bounded deadline");
  end
endmodule
