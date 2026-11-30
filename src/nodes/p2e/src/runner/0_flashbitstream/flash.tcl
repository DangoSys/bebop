# Flash bitstream to FPGA
# This script is called by run.tcl

proc voltage_fpga_id {fpga_location} {
    if {![regexp {^([0-9]+)\.([A-E])$} $fpga_location -> board slot]} {
        error "invalid FPGA location: $fpga_location"
    }
    return "$board.[expr {[scan $slot %c] - [scan A %c]}]"
}

proc flash_bitstream {fpga_location design_fpga {multi_fpga 0}} {
    puts "========== Flashing Bitstream =========="

    # Load design from current directory
    design .

    # Connect to hardware server
    if {$multi_fpga} {
        # hw_server takes one target per case FPGA, in case order (0.A, 0.B,
        # ..., 1.A, ...). Case board b runs on board <location board> + b, at
        # the same FPGA slot; boards with the same cabling keep the design's
        # inter-FPGA links.
        if {![regexp {^([0-9]+)\.A$} $fpga_location -> board]} {
            error "a multi-FPGA case starts at FPGA A of a board, got $fpga_location"
        }
        set parts {}
        foreach part [glob -types d fpgaCompDir/part_b*_f*] {
            regexp {^part_b([0-9]+)_f([0-9]+)$} [file tail $part] -> design_board design_fpga_index
            lappend parts [list $design_board $design_fpga_index]
        }
        set locations {}
        foreach part [lsort -integer -index 0 [lsort -integer -index 1 $parts]] {
            lassign $part design_board design_fpga_index
            lappend locations "[expr {$board + $design_board}].[format %c [expr {[scan A %c] + $design_fpga_index}]]"
        }
        hw_server . -location [join $locations ,]
    } else {
        hw_server . -location $fpga_location
    }

    # Configure DDR voltage (required for DDR4 to work)
    # Bank 3,4,5 need 1.2V for DDR4, addressed on the case's own FPGA.
    puts "Configuring DDR voltage..."
    set_phc_vol -id [voltage_fpga_id $design_fpga] -bank 3,4,5 -voltage 1.2

    # Download bitstream to FPGA
    download
    after 1000

    puts "Bitstream flashed successfully"

    # Signal host that flash is done and wait for host init
    set flag_file "flash_done.flag"
    set host_init_file "host_init_done.flag"

    set fd [open $flag_file w]
    close $fd
    puts "Waiting for host to initialize CTB..."

    while {![file exists $host_init_file]} {
        after 100
    }
    puts "Host CTB initialization complete"
}
