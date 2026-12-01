"""Independent finite checks of the deliberately restricted reference model."""
from collections import Counter
from dataclasses import replace
from itertools import product
import unittest

from model import Base, FrozenReport, Journal, Refused, Vote, certificate, exclude_old_certificate, possible_old_support


def base(count):
    peers = tuple(range(count))
    return Base("exact-canonical-base", peers, peers)


def frozen_report(context, voter, value, round=1):
    return FrozenReport(context, voter, None if value is None else Vote(context, voter, value, round, 0))


class ExclusionProofTests(unittest.TestCase):
    def test_majority_freeze_is_not_enough(self):
        context = base(3)
        reports = (frozen_report(context, 0, 0), frozen_report(context, 1, 1))
        self.assertEqual(possible_old_support(context, reports), 2)
        self.assertFalse(exclude_old_certificate(context, reports))
        # Missing voter could already have sent its old signature to a
        # disconnected candidate. Local absence of the certificate proves nothing.
        hidden = Vote(context, 2, 0, 1, 0)
        self.assertTrue(certificate(context, 0, 1, 0, (reports[0].highest_old_vote, hidden)))

    def test_sufficient_partial_and_complete_reports(self):
        context = base(5)
        reports = tuple(frozen_report(context, voter, voter) for voter in range(4))
        self.assertFalse(exclude_old_certificate(context, reports[:3]))
        self.assertTrue(exclude_old_certificate(context, reports))
        self.assertEqual(possible_old_support(context, reports), 2)
        # Never-voted reports make an exclusion proof possible sooner.
        empty = tuple(frozen_report(context, voter, None) for voter in range(3))
        self.assertTrue(exclude_old_certificate(context, empty))
        self.assertFalse(exclude_old_certificate(context, empty[:2]))
        self.assertTrue(exclude_old_certificate(context, reports + (frozen_report(context, 4, 4),)))

    def test_higher_rounds_do_not_erase_older_signatures(self):
        context = base(3)
        journals = [Journal(context, voter) for voter in context.voters]
        old = []
        reports = []
        for voter, journal in enumerate(journals):
            journal, vote = journal.cast(0, 1, 0)
            old.append(vote)
            journal, _ = journal.cast(0, 2 + voter, 0)
            journal, report = journal.freeze()
            reports.append(report)
        self.assertTrue(certificate(context, 0, 1, 0, tuple(old[:2])))
        self.assertEqual(len({r.highest_old_vote.round for r in reports}), 3)
        self.assertFalse(exclude_old_certificate(context, tuple(reports)))

    def test_mismatched_context_duplicate_and_invalid_membership_refused(self):
        context = base(3)
        report = frozen_report(context, 0, None)
        other = replace(context, context="other-checkpoint")
        with self.assertRaises(Refused):
            exclude_old_certificate(context, (report, report))
        with self.assertRaises(Refused):
            exclude_old_certificate(context, (report, frozen_report(other, 1, None)))
        with self.assertRaises(Refused):
            frozen_report(context, 3, None)
        with self.assertRaises(Refused):
            frozen_report(context, 0, 3)
        with self.assertRaises(Refused):
            Base("bad", (0, 0, 1), (0,))
        with self.assertRaises(Refused):
            FrozenReport(context, 0, Vote(context, 1, 0, 1, 0))
        with self.assertRaises(Refused):
            FrozenReport(context, 0, Vote(context, 0, 0, 1, 1))

    def test_exhaustive_missing_voter_completions(self):
        # Independent oracle enumerates every possible value assignment of
        # absent voters instead of deriving the candidate-count bound.
        # Rounds are deliberately relaxed in the oracle: all same-value
        # votes might have signed a common earlier round.
        expected_patterns = 0
        expected_completions = 0
        excluded_patterns = 0
        for count in (1, 2, 3, 4, 5):
            context = base(count)
            choices = (None, *context.eligible)
            for pattern in product(("missing", *choices), repeat=count):
                reports = tuple(frozen_report(context, voter, value)
                                for voter, value in enumerate(pattern) if value != "missing")
                unknown = pattern.count("missing")
                oracle_possible = False
                for hidden in product(choices, repeat=unknown):
                    it = iter(hidden)
                    resolved = [next(it) if item == "missing" else item for item in pattern]
                    votes = Counter(value for value in resolved if value is not None)
                    oracle_possible |= any(amount >= context.quorum for amount in votes.values())
                    expected_completions += 1
                excluded = exclude_old_certificate(context, reports)
                self.assertEqual(excluded, not oracle_possible, pattern)
                expected_patterns += 1
                excluded_patterns += excluded
        self.assertEqual(expected_patterns, sum((n + 2)**n for n in (1, 2, 3, 4, 5)))
        self.assertEqual(expected_completions, sum((2 * (n + 1))**n for n in (1, 2, 3, 4, 5)))
        print(f"FROZEN_EXCLUSION_ORACLE patterns={expected_patterns} completions={expected_completions} excluded={excluded_patterns}")


class JournalTests(unittest.TestCase):
    def test_frozen_state_survives_restart_and_rejects_old_votes(self):
        context = base(3)
        journal, old = Journal(context, 0).cast(0, 1, 0)
        journal, report = journal.freeze()
        restarted = replace(journal)
        self.assertEqual(restarted.freeze(), (journal, report))
        with self.assertRaises(Refused):
            restarted.cast(0, 2, 0)
        with self.assertRaises(Refused):
            restarted.cast(1, 2, 0)
        with self.assertRaises(Refused):
            restarted.cast(1, 1, 1)
        self.assertEqual(restarted.old, old)

    def test_single_distinct_reset_and_delayed_old_vote(self):
        context = base(3)
        a, old_a = Journal(context, 0).cast(0, 1, 0)
        b, old_b = Journal(context, 1).cast(1, 1, 0)
        c = Journal(context, 2)
        a, ra = a.freeze()
        b, rb = b.freeze()
        c, rc = c.freeze()
        reports = (ra, rb, rc)
        self.assertTrue(exclude_old_certificate(context, reports))
        # Crash/restart before proof publication keeps the original vote
        # and permanent freeze. No timeout, deletion or replacement.
        a = replace(a)
        a = a.reopen(reports)
        b = b.reopen(reports)
        a, new_a = a.cast(1, 1, 1)
        b, new_b = b.cast(1, 1, 1)
        self.assertTrue(certificate(context, 1, 1, 1, (new_a, new_b), reports))
        self.assertFalse(certificate(context, 1, 1, 1, (new_a, new_b)))
        self.assertFalse(certificate(context, 1, 1, 1, (new_a, new_b), reports[:2]))
        self.assertFalse(certificate(context, 1, 1, 1, (new_a, new_b), (ra, ra, rb, rc)))
        self.assertFalse(certificate(context, 1, 1, 1, (old_b, new_a), reports))
        self.assertFalse(certificate(context, 0, 1, 0, (old_a, old_b)))
        self.assertFalse(certificate(context, 1, 1, 1, (new_a, new_a), reports))
        self.assertEqual(a.reopen(tuple(reversed(reports))), a)
        with self.assertRaises(Refused):
            a.cast(2, 2, 1)
        with self.assertRaises(Refused):
            a.cast(0, 9, 0)
        self.assertEqual(a.old, old_a)
        self.assertEqual(b.old, old_b)

    def test_unreported_voter_can_join_only_after_local_freeze(self):
        context = base(5)
        journals = [Journal(context, voter) for voter in context.voters]
        reports = []
        for voter in range(4):
            journals[voter], _ = journals[voter].cast(voter, 1, 0)
            journals[voter], report = journals[voter].freeze()
            reports.append(report)
        self.assertTrue(exclude_old_certificate(context, tuple(reports)))
        missing, old_vote = journals[4].cast(0, 1, 0)
        missing = missing.reopen(tuple(reports))
        self.assertEqual(missing.frozen.highest_old_vote, old_vote)
        self.assertEqual(missing.old, old_vote)
        missing, new_vote = missing.cast(1, 1, 1)
        self.assertEqual(new_vote.phase, 1)
        with self.assertRaises(Refused):
            missing.cast(0, 2, 0)

    def test_known_certificate_or_local_report_conflict_denies(self):
        context = base(3)
        journal, old = Journal(context, 0).cast(0, 1, 0)
        contradictory = tuple(frozen_report(context, voter, None) for voter in context.voters)
        self.assertTrue(exclude_old_certificate(context, contradictory))
        with self.assertRaises(Refused):
            journal.reopen(contradictory)
        known = replace(journal, known_certificate=True)
        with self.assertRaises(Refused):
            known.freeze()
        with self.assertRaises(Refused):
            known.reopen(contradictory)
        self.assertEqual(known.old, old)

    def test_different_sufficient_proofs_share_one_reset_slot(self):
        context = Base("stable-roster", (0, 1, 2, 3, 4), (0, 1))
        frozen_pairs = [Journal(context, voter).freeze() for voter in context.voters]
        journals = [pair[0] for pair in frozen_pairs]
        reports = tuple(pair[1] for pair in frozen_pairs)
        first = reports[:3]
        second = reports[2:]
        self.assertNotEqual(first, second)
        self.assertTrue(exclude_old_certificate(context, first))
        self.assertTrue(exclude_old_certificate(context, second))
        a, va = journals[0].reopen(first).cast(0, 1, 1)
        b, vb = journals[2].reopen(second).cast(0, 1, 1)
        c, vc = journals[4].reopen(first).cast(0, 1, 1)
        self.assertTrue(certificate(context, 0, 1, 1, (va, vb, vc), first))
        self.assertTrue(certificate(context, 0, 1, 1, (va, vb, vc), second))
        self.assertEqual(a.reopen(second), a)
        self.assertEqual(b.reopen(first), b)
        with self.assertRaises(Refused):
            c.reopen(second).cast(1, 2, 1)
        # A headless voter belongs to the quorum but cannot become a candidate.
        with self.assertRaises(Refused):
            c.cast(4, 2, 1)

    def test_exhaustive_new_phase_majority_intersection(self):
        checked = 0
        for count in (3, 5):
            context = base(count)
            exclusion = tuple(frozen_report(context, voter, None) for voter in context.voters)
            # Each correct original voter has one immutable new-phase value.
            # Enumerate every assignment, including uncast votes.
            for values in product((None, *context.eligible), repeat=count):
                ballots = [Vote(context, voter, value, 1, 1) for voter, value in enumerate(values)
                           if value is not None]
                winners = [candidate for candidate in context.eligible
                           if certificate(context, candidate, 1, 1,
                                          tuple(vote for vote in ballots if vote.candidate == candidate),
                                          exclusion)]
                self.assertLessEqual(len(winners), 1, values)
                checked += 1
        self.assertEqual(checked, 4**3 + 6**5)
        print(f"RESET_INTERSECTION assignments={checked}")


if __name__ == "__main__":
    unittest.main()
