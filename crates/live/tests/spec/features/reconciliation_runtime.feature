Feature: Runtime reconciliation
  The execution manager checks AAPL orders and positions against evidence
  from execution clients after startup.

  Rule: Unacknowledged submissions retain their identity when automatic recovery ends

    Scenario: Accept late venue evidence after exhausting the submission recovery budget
      Given AAPL order O-1 is submitted with a 3-check RetainUnresolved budget
      When three in-flight checks pass without an acknowledgement
      Then the execution client receives two queries for O-1
      And recovery records one exhaustion diagnostic for O-1 at check 3
      And AAPL order O-1 is SUBMITTED with 0 shares filled
      When two more in-flight checks and an open-order poll find no venue evidence
      Then the execution client still has only two queries for O-1
      And recovery records no further exhaustion diagnostic
      And AAPL order O-1 is SUBMITTED with 0 shares filled
      When the venue sends an acceptance for O-1
      Then AAPL order O-1 is ACCEPTED with 0 shares filled

  Rule: Open-only polling queries missing orders before applying a status change

    Scenario: Keep an accepted order open when the targeted lookup finds no report
      Given the cache has accepted AAPL order O-1 from 1 minute ago
      And the targeted lookup threshold is 2 open-order omissions
      When an open-order poll omits all orders
      Then targeted lookups for O-1 total 0
      And AAPL order O-1 is ACCEPTED with 0 shares filled
      When an open-order poll omits all orders
      Then targeted lookups for O-1 total 1
      And AAPL order O-1 is ACCEPTED with 0 shares filled

    Scenario: Apply an authoritative fill once when the stream repeats the recovered trade
      Given the cache has accepted AAPL order O-1 from 1 minute ago
      And the targeted lookup threshold is 1 open-order omission
      When an open-order poll omits all orders
      Then AAPL order O-1 is ACCEPTED with 0 shares filled
      When a targeted lookup reports O-1 as FILLED without any trade
      Then targeted lookups for O-1 total 2
      And fill requests for O-1 total 1
      And AAPL order O-1 is ACCEPTED with 0 shares filled
      When the venue returns authoritative trade T-1 for O-1 on the next poll
      Then targeted lookups for O-1 total 3
      And fill requests for O-1 total 2
      And AAPL order O-1 is FILLED with 5 shares filled
      And trade T-1 accounts for 5 AAPL shares at 180.00 USD and 1.25 USD commission
      When the private execution stream repeats trade T-1
      Then AAPL order O-1 is FILLED with 5 shares filled
      And trade T-1 accounts for 5 AAPL shares at 180.00 USD and 1.25 USD commission

    Scenario: Limit targeted lookups to recent orders and defer excess queries
      Given the cache has accepted AAPL order O-OLD from 61 minutes ago
      And the cache has accepted AAPL order O-1 from 1 minute ago
      And the cache has accepted AAPL order O-2 from 1 minute ago
      And the targeted lookup threshold is 1 open-order omission
      And open-only polling looks back 60 minutes with at most 1 targeted lookup per cycle
      When an open-order poll omits all orders
      Then the execution client receives a bulk request covering the last 60 minutes
      And the execution client receives one targeted lookup for a recent order
      When an open-order poll omits all orders
      Then targeted lookups for O-OLD total 0
      And targeted lookups for O-1 total 1
      And targeted lookups for O-2 total 1
      And AAPL order O-OLD is ACCEPTED with 0 shares filled
      And AAPL order O-1 is ACCEPTED with 0 shares filled
      And AAPL order O-2 is ACCEPTED with 0 shares filled

  Rule: Position checks require complete client coverage to infer flatness from an omission
    The check evaluates explicit reports together for each account and instrument.

    Scenario Outline: Evaluate a position discrepancy given <response>
      Given the cache holds 5 AAPL shares in account XNAS-001
      Then account XNAS-001 has 5 open AAPL shares
      When the responsible client's position poll returns <response>
      Then account XNAS-001 has <shares> open AAPL shares

      Examples:
        | response                       | shares |
        | an explicit flat report        | 0      |
        | an omission with full coverage | 0      |
        | an omission with no coverage   | 5      |
        | a query error                  | 5      |

    Scenario: Scope omission-based discrepancies to each execution account
      Given the cache holds 5 AAPL shares in account XNAS-001
      And the cache holds 7 AAPL shares in account XNAS-002
      Then account XNAS-001 has 5 open AAPL shares
      And account XNAS-002 has 7 open AAPL shares
      When the first client omits its position without coverage and the second omits with full coverage
      Then account XNAS-001 has 5 open AAPL shares
      And account XNAS-002 has 0 open AAPL shares
