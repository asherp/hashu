# Terms of sale

Markdown terms the mint serves at `/terms/` when `HASHU_TERMS_FILE` points
at one (compose mounts this folder at `/etc/hashu/terms`), and links from
the checkout's "I agree to the seller's terms of sale" box.

`service-terms.md` is Hashu's Hashrate Service and Supplier Terms, the
terms mint.hashu.io sells vouchers and hosts suppliers under. It names the
operator only through placeholders, which the mint fills from its settings
when it starts:

| Placeholder | Setting | Example |
| --- | --- | --- |
| `{{SELLER_NAME}}` | `HASHU_SELLER_NAME` | `Example Mining, LLC` |
| `{{SELLER_ENTITY}}` | `HASHU_SELLER_ENTITY` | `a Delaware limited liability company` |
| `{{GOVERNING_LAW}}` | `HASHU_TERMS_GOVERNING_LAW` | `the State of Delaware` |
| `{{ARBITRATION_RULES}}` | `HASHU_TERMS_ARBITRATION_RULES` | `the American Arbitration Association's Consumer Arbitration Rules` |
| `{{ARBITRATION_VENUE}}` | `HASHU_TERMS_ARBITRATION_VENUE` | `New Castle County, Delaware` |
| `{{CONTACT}}` | `HASHU_TERMS_CONTACT` | `terms@example.com` |

If the file uses a placeholder whose setting is empty, or one the mint
doesn't know, the mint refuses to start. Nothing defaults to anyone's
name, law or courts.

If you run your own mint, you are its seller. You can use this file with
your own settings, or edit a copy (the rest of the text still describes
Hashu's sites and service) and point `HASHU_TERMS_FILE` at it. Have a
lawyer read whatever you publish. The git history of this folder is the
record of every version.
