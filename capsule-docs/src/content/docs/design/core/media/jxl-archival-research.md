---
title: JXL Archival Research
description: The open question of whether a JXL could ever stand in for some originals, and the rule that bounds any answer
maturity: draft
audit: none
governs: none # a research question; no code
---

Originals dominate storage. A JPEG can be rebuilt bit for bit from a smaller JXL, and a lossy JXL can look identical to its source at a fraction of the size. The question is whether either could ever stand in for some originals, for which kinds of image, and at what cost. The research plan is [#1397](https://github.com/Capsulsaurus/Capsule/issues/1397). Nothing is built and nothing has been measured.

## Safety Rule

The answer cannot change v1: no original is replaced (:rule[design/thumbnails#M2]). The experiments read copies, write to no library, and produce a report. A good result permits a design proposal, never a default.

## Acceptance

The thresholds and the images are fixed in the issue before any run. RAW data, files that fail to decode, and files holding data a JXL cannot represent stay out of any lossy proposal.
