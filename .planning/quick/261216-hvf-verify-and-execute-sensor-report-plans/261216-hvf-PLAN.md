# Sensor report experiment

1. Stage an agent plan and RON that consume two signed little-endian readings. Separate the trusted file, compute and loopback POST grants.
2. Add verify and execute commands for this three-step workflow. Check the full plan before data access, compare IR output with an independent host calculation, and send only approved status JSON. Audit actual reads and POST attempts.
3. Exercise the ten proposed cases with a local recording server, invalid bindings and transport failures. Run the verifier suite and document reproduction and limits.
