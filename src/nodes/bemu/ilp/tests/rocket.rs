mod tests {
    use bebop_bemu_ilp::Rocket;
    use generic::timing::CpuTiming;
    use mlp::DirectMapped;

    #[test]
    fn integer_memory_uses_both_store_sources_and_the_load_width() {
        let mut timing = Rocket::new(DirectMapped::new(4, 0), DirectMapped::new(4, 7));
        for (pc, instruction, decoded, base, expected) in [
            (0x1000, 0x0070_8283, 0x0070_8283, 0x1800, 11), // lb x5,7(x1), cold line
            (0x1004, 0xfe51_0fa3, 0xfe51_0fa3, 0x1808, 3),  // sb x5,-1(x2), waits for data
            (0x1008, 0x0000_a283, 0x0000_a283, 0x1800, 1),  // lw x5,0(x1), warm line
            (0x100c, 0x0002_a023, 0x0002_a023, 0x1808, 2),  // sw x0,0(x5), waits for address
            (0x1010, 0x4100, 0x0005_2403, 0x1800, 1),       // c.lw s0,0(a0)
            (0x1012, 0x0020_9003, 0x0020_9003, 0x1840, 8),  // lh x0,2(x1), next line
            (0x1016, 0x0000_0013, 0x0000_0013, 0, 1),       // x0 remains ready
        ] {
            assert_eq!(timing.instruction(pc, instruction, decoded, base), expected);
        }
    }

    #[test]
    fn rocket_streams_hits_and_pays_redirects_and_load_use() {
        let mut timing = Rocket::new(DirectMapped::new(64, 40), DirectMapped::new(64, 40));
        for (pc, instruction, cycles) in [
            // The first instruction misses the I$; the next ones in its line stream.
            (0x1000, 0x13, 1 + 3 + 40),
            (0x1004, 0x1, 1),
            // ld x10, 0(x11) misses the D$, then a use of x10.
            (0x1006, 0x0005_b503, 1 + 40),
            (0x100a, 0x0005_0593, 2),
            // A taken jump to a compressed instruction in the same line.
            (0x1020, 0x1, 4),
            // A redirect to a 4-byte instruction in the upper halfword.
            (0x1032, 0x13, 5),
        ] {
            let decoded = if instruction & 3 == 3 {
                instruction
            } else {
                generic::riscv::expand_compressed(instruction as u16).unwrap()
            };
            assert_eq!(timing.instruction(pc, instruction, decoded, 0), cycles);
        }
    }
}
