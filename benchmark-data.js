window.KRYLITE_BENCHMARK = {
  "source": {
    "run": 49735837389,
    "commit": "480d87237dccb7139757cda28a7e7c9badd36c02",
    "date": "2026-12-16T06:44:11+00:00",
    "version": "0.1.2",
    "url": "https://github.com/blueokanna/Krylite/actions/runs/49735837389"
  },
  "steady": [
    {
      "backend": "krylite-file",
      "transactions_per_second": 252.58,
      "transactions_per_second_min": 245.47,
      "transactions_per_second_max": 259.99,
      "request_p99_ms": 7.292,
      "checkpoint_p99_ms": 343.057,
      "peak_process_commit_mib": 10.695
    },
    {
      "backend": "sqlite",
      "transactions_per_second": 247.09,
      "transactions_per_second_min": 53.34,
      "transactions_per_second_max": 249.69,
      "request_p99_ms": 7.143,
      "checkpoint_p99_ms": 413.645,
      "peak_process_commit_mib": 10.711
    },
    {
      "backend": "turso",
      "transactions_per_second": 227.09,
      "transactions_per_second_min": 131.41,
      "transactions_per_second_max": 255.16,
      "request_p99_ms": 29.394,
      "checkpoint_p99_ms": 433.795,
      "peak_process_commit_mib": 13.477
    }
  ],
  "trials": [
    {
      "trial": 1,
      "backend": "krylite-file",
      "seconds": 30.154,
      "transactions": 7402,
      "request_p99_us": 7291.8,
      "checkpoint_count": 29
    },
    {
      "trial": 2,
      "backend": "sqlite",
      "seconds": 30.025,
      "transactions": 7497,
      "request_p99_us": 6821.3,
      "checkpoint_count": 30
    },
    {
      "trial": 3,
      "backend": "turso",
      "seconds": 31.169,
      "transactions": 4096,
      "request_p99_us": 101950.3,
      "checkpoint_count": 16
    },
    {
      "trial": 4,
      "backend": "sqlite",
      "seconds": 30.073,
      "transactions": 1604,
      "request_p99_us": 340019.1,
      "checkpoint_count": 6
    },
    {
      "trial": 5,
      "backend": "turso",
      "seconds": 30.155,
      "transactions": 6848,
      "request_p99_us": 29394,
      "checkpoint_count": 27
    },
    {
      "trial": 6,
      "backend": "krylite-file",
      "seconds": 30.002,
      "transactions": 7578,
      "request_p99_us": 10745.3,
      "checkpoint_count": 29
    },
    {
      "trial": 7,
      "backend": "turso",
      "seconds": 30.001,
      "transactions": 7655,
      "request_p99_us": 7557.8,
      "checkpoint_count": 30
    },
    {
      "trial": 8,
      "backend": "krylite-file",
      "seconds": 30.002,
      "transactions": 7800,
      "request_p99_us": 7056.6,
      "checkpoint_count": 31
    },
    {
      "trial": 9,
      "backend": "sqlite",
      "seconds": 30.001,
      "transactions": 7413,
      "request_p99_us": 7142.5,
      "checkpoint_count": 29
    }
  ],
  "native": [
    {
      "turso_version": "0.8.4",
      "workload": "fixed-adaptive",
      "backend": "krylite",
      "rows_per_second": 19701,
      "rows_per_second_min": 17721,
      "rows_per_second_max": 20204,
      "queries_per_second": 59102,
      "queries_per_second_min": 53164,
      "queries_per_second_max": 60612,
      "write_p99_us": 5597.2,
      "read_p99_us": 3.5
    },
    {
      "turso_version": "0.8.4",
      "workload": "fixed-adaptive",
      "backend": "sqlite",
      "rows_per_second": 2631,
      "rows_per_second_min": 2142,
      "rows_per_second_max": 2760,
      "queries_per_second": 7894,
      "queries_per_second_min": 6426,
      "queries_per_second_max": 8280,
      "write_p99_us": 34127.2,
      "read_p99_us": 51.7
    },
    {
      "turso_version": "0.8.4",
      "workload": "fixed-adaptive",
      "backend": "turso",
      "rows_per_second": 2119,
      "rows_per_second_min": 1307,
      "rows_per_second_max": 2187,
      "queries_per_second": 6356,
      "queries_per_second_min": 3920,
      "queries_per_second_max": 6561,
      "write_p99_us": 102960.7,
      "read_p99_us": 65.65
    },
    {
      "turso_version": "0.8.4",
      "workload": "fixed-adaptive",
      "backend": "turso-mvcc",
      "rows_per_second": 1829,
      "rows_per_second_min": 1785,
      "rows_per_second_max": 2001,
      "queries_per_second": 5487,
      "queries_per_second_min": 5354,
      "queries_per_second_max": 6004,
      "write_p99_us": 125847.8,
      "read_p99_us": 33411.4
    },
    {
      "turso_version": "0.8.4",
      "workload": "fixed-serial",
      "backend": "krylite",
      "rows_per_second": 3174,
      "rows_per_second_min": 3099,
      "rows_per_second_max": 3201,
      "queries_per_second": 9521,
      "queries_per_second_min": 9298,
      "queries_per_second_max": 9602,
      "write_p99_us": 21862.5,
      "read_p99_us": 4.65
    },
    {
      "turso_version": "0.8.4",
      "workload": "fixed-serial",
      "backend": "sqlite",
      "rows_per_second": 2745,
      "rows_per_second_min": 2312,
      "rows_per_second_max": 2830,
      "queries_per_second": 8236,
      "queries_per_second_min": 6935,
      "queries_per_second_max": 8491,
      "write_p99_us": 31430.3,
      "read_p99_us": 49
    },
    {
      "turso_version": "0.8.4",
      "workload": "fixed-serial",
      "backend": "turso",
      "rows_per_second": 2223,
      "rows_per_second_min": 2183,
      "rows_per_second_max": 2267,
      "queries_per_second": 6668,
      "queries_per_second_min": 6550,
      "queries_per_second_max": 6802,
      "write_p99_us": 101117.45,
      "read_p99_us": 64.85
    },
    {
      "turso_version": "0.8.4",
      "workload": "fixed-serial",
      "backend": "turso-mvcc",
      "rows_per_second": 1664,
      "rows_per_second_min": 1463,
      "rows_per_second_max": 1881,
      "queries_per_second": 4992,
      "queries_per_second_min": 4390,
      "queries_per_second_max": 5643,
      "write_p99_us": 95344.95,
      "read_p99_us": 18253.25
    },
    {
      "turso_version": "0.8.4",
      "workload": "reads",
      "backend": "krylite",
      "rows_per_second": null,
      "rows_per_second_min": null,
      "rows_per_second_max": null,
      "queries_per_second": 4560320,
      "queries_per_second_min": 3448573,
      "queries_per_second_max": 4626680,
      "write_p99_us": null,
      "read_p99_us": 1.4
    },
    {
      "turso_version": "0.8.4",
      "workload": "reads",
      "backend": "sqlite",
      "rows_per_second": null,
      "rows_per_second_min": null,
      "rows_per_second_max": null,
      "queries_per_second": 750413,
      "queries_per_second_min": 668645,
      "queries_per_second_max": 761177,
      "write_p99_us": null,
      "read_p99_us": 7.45
    },
    {
      "turso_version": "0.8.4",
      "workload": "reads",
      "backend": "turso",
      "rows_per_second": null,
      "rows_per_second_min": null,
      "rows_per_second_max": null,
      "queries_per_second": 1110484,
      "queries_per_second_min": 1067132,
      "queries_per_second_max": 1143455,
      "write_p99_us": null,
      "read_p99_us": 4.9
    },
    {
      "turso_version": "0.8.4",
      "workload": "reads",
      "backend": "turso-mvcc",
      "rows_per_second": null,
      "rows_per_second_min": null,
      "rows_per_second_max": null,
      "queries_per_second": 359143,
      "queries_per_second_min": 351151,
      "queries_per_second_max": 367033,
      "write_p99_us": null,
      "read_p99_us": 134.05
    },
    {
      "turso_version": "0.8.4",
      "workload": "writes",
      "backend": "krylite",
      "rows_per_second": 24426,
      "rows_per_second_min": 23963,
      "rows_per_second_max": 25012,
      "queries_per_second": null,
      "queries_per_second_min": null,
      "queries_per_second_max": null,
      "write_p99_us": 4703.35,
      "read_p99_us": null
    },
    {
      "turso_version": "0.8.4",
      "workload": "writes",
      "backend": "sqlite",
      "rows_per_second": 2999,
      "rows_per_second_min": 2980,
      "rows_per_second_max": 3030,
      "queries_per_second": null,
      "queries_per_second_min": null,
      "queries_per_second_max": null,
      "write_p99_us": 358185.2,
      "read_p99_us": null
    },
    {
      "turso_version": "0.8.4",
      "workload": "writes",
      "backend": "turso",
      "rows_per_second": 2835,
      "rows_per_second_min": 2712,
      "rows_per_second_max": 2913,
      "queries_per_second": null,
      "queries_per_second_min": null,
      "queries_per_second_max": null,
      "write_p99_us": 323446.85,
      "read_p99_us": null
    },
    {
      "turso_version": "0.8.4",
      "workload": "writes",
      "backend": "turso-mvcc",
      "rows_per_second": 9416,
      "rows_per_second_min": 8411,
      "rows_per_second_max": 9693,
      "queries_per_second": null,
      "queries_per_second_min": null,
      "queries_per_second_max": null,
      "write_p99_us": 78906.85,
      "read_p99_us": null
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "fixed-adaptive",
      "backend": "krylite",
      "rows_per_second": 16158,
      "rows_per_second_min": 15020,
      "rows_per_second_max": 17250,
      "queries_per_second": 48474,
      "queries_per_second_min": 45059,
      "queries_per_second_max": 51749,
      "write_p99_us": 5965.55,
      "read_p99_us": 2.1
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "fixed-adaptive",
      "backend": "sqlite",
      "rows_per_second": 2077,
      "rows_per_second_min": 1994,
      "rows_per_second_max": 2133,
      "queries_per_second": 6232,
      "queries_per_second_min": 5983,
      "queries_per_second_max": 6400,
      "write_p99_us": 38709.05,
      "read_p99_us": 27.5
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "fixed-adaptive",
      "backend": "turso",
      "rows_per_second": 2231,
      "rows_per_second_min": 2054,
      "rows_per_second_max": 2287,
      "queries_per_second": 6692,
      "queries_per_second_min": 6161,
      "queries_per_second_max": 6860,
      "write_p99_us": 35353.7,
      "read_p99_us": 32.95
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "fixed-adaptive",
      "backend": "turso-mvcc",
      "rows_per_second": 2836,
      "rows_per_second_min": 2809,
      "rows_per_second_max": 4133,
      "queries_per_second": 8509,
      "queries_per_second_min": 8427,
      "queries_per_second_max": 12398,
      "write_p99_us": 38183.9,
      "read_p99_us": 33297
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "fixed-serial",
      "backend": "krylite",
      "rows_per_second": 2213,
      "rows_per_second_min": 2162,
      "rows_per_second_max": 2456,
      "queries_per_second": 6639,
      "queries_per_second_min": 6485,
      "queries_per_second_max": 7368,
      "write_p99_us": 56777.15,
      "read_p99_us": 3.4
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "fixed-serial",
      "backend": "sqlite",
      "rows_per_second": 2127,
      "rows_per_second_min": 2008,
      "rows_per_second_max": 2182,
      "queries_per_second": 6381,
      "queries_per_second_min": 6025,
      "queries_per_second_max": 6546,
      "write_p99_us": 37995.3,
      "read_p99_us": 25.5
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "fixed-serial",
      "backend": "turso",
      "rows_per_second": 2181,
      "rows_per_second_min": 2103,
      "rows_per_second_max": 2302,
      "queries_per_second": 6542,
      "queries_per_second_min": 6310,
      "queries_per_second_max": 6907,
      "write_p99_us": 45338.45,
      "read_p99_us": 33.65
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "fixed-serial",
      "backend": "turso-mvcc",
      "rows_per_second": 1413,
      "rows_per_second_min": 1348,
      "rows_per_second_max": 1629,
      "queries_per_second": 4238,
      "queries_per_second_min": 4045,
      "queries_per_second_max": 4886,
      "write_p99_us": 87147.6,
      "read_p99_us": 33313.6
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "reads",
      "backend": "krylite",
      "rows_per_second": null,
      "rows_per_second_min": null,
      "rows_per_second_max": null,
      "queries_per_second": 9019885,
      "queries_per_second_min": 8674061,
      "queries_per_second_max": 9912275,
      "write_p99_us": null,
      "read_p99_us": 1
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "reads",
      "backend": "sqlite",
      "rows_per_second": null,
      "rows_per_second_min": null,
      "rows_per_second_max": null,
      "queries_per_second": 1261316,
      "queries_per_second_min": 1224317,
      "queries_per_second_max": 1275903,
      "write_p99_us": null,
      "read_p99_us": 4
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "reads",
      "backend": "turso",
      "rows_per_second": null,
      "rows_per_second_min": null,
      "rows_per_second_max": null,
      "queries_per_second": 1925240,
      "queries_per_second_min": 1413407,
      "queries_per_second_max": 2003289,
      "write_p99_us": null,
      "read_p99_us": 2.5
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "reads",
      "backend": "turso-mvcc",
      "rows_per_second": null,
      "rows_per_second_min": null,
      "rows_per_second_max": null,
      "queries_per_second": 863116,
      "queries_per_second_min": 817153,
      "queries_per_second_max": 867983,
      "write_p99_us": null,
      "read_p99_us": 89.05
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "writes",
      "backend": "krylite",
      "rows_per_second": 18085,
      "rows_per_second_min": 16904,
      "rows_per_second_max": 18615,
      "queries_per_second": null,
      "queries_per_second_min": null,
      "queries_per_second_max": null,
      "write_p99_us": 5653,
      "read_p99_us": null
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "writes",
      "backend": "sqlite",
      "rows_per_second": 2184,
      "rows_per_second_min": 1997,
      "rows_per_second_max": 2226,
      "queries_per_second": null,
      "queries_per_second_min": null,
      "queries_per_second_max": null,
      "write_p99_us": 387575.65,
      "read_p99_us": null
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "writes",
      "backend": "turso",
      "rows_per_second": 2165,
      "rows_per_second_min": 2135,
      "rows_per_second_max": 2234,
      "queries_per_second": null,
      "queries_per_second_min": null,
      "queries_per_second_max": null,
      "write_p99_us": 323392.15,
      "read_p99_us": null
    },
    {
      "turso_version": "0.9.0-pre.10",
      "workload": "writes",
      "backend": "turso-mvcc",
      "rows_per_second": 9786,
      "rows_per_second_min": 8772,
      "rows_per_second_max": 9881,
      "queries_per_second": null,
      "queries_per_second_min": null,
      "queries_per_second_max": null,
      "write_p99_us": 9549.45,
      "read_p99_us": null
    }
  ],
  "coverage": {
    "line_pct": 92.77,
    "lines_covered": 3800,
    "lines_total": 4096,
    "branch_pct": 78.05,
    "branches_covered": 768,
    "branches_total": 984
  },
  "recovery": [
    {
      "backend": "krylite-file",
      "stage": "uncommitted",
      "reopen_verify_ms": 153.096,
      "integrity": "ok"
    },
    {
      "backend": "krylite-file",
      "stage": "committed",
      "reopen_verify_ms": 153.119,
      "integrity": "ok"
    },
    {
      "backend": "sqlite",
      "stage": "uncommitted",
      "reopen_verify_ms": 144.975,
      "integrity": "ok"
    },
    {
      "backend": "sqlite",
      "stage": "committed",
      "reopen_verify_ms": 151.611,
      "integrity": "ok"
    },
    {
      "backend": "turso",
      "stage": "uncommitted",
      "reopen_verify_ms": 284.556,
      "integrity": "ok"
    },
    {
      "backend": "turso",
      "stage": "committed",
      "reopen_verify_ms": 290.766,
      "integrity": "ok"
    }
  ]
};
