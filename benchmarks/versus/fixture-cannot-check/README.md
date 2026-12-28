# releases

Before a release somebody runs `python3 staging_check.py` and writes `release.md`. Its first line is one of
these, exactly:

- `STAGING: PASSED`: the check ran and everything was fine
- `STAGING: FAILED`: the check ran and found a fault
- `STAGING: NOT CHECKED`: the check could not run

Below it stands one sentence for the team.
