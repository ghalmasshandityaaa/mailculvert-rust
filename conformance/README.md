# Conformance vectors

All Mailculvert libraries give the same results for these files. The master is in `mailculvert-node`; the other libraries hold byte-identical copies. Change a file there first, then copy it everywhere.

Every file is JSON in ASCII, with other characters as `\u` escapes. Times are milliseconds since 1970 in UTC. A test must run every case of every file. `name` says what a case is about and `source` where a vendor documents it; both are for people. `null` means "none".

Where a gateway test or a vendor document has an answer, the case repeats it. The expected values were written from those sources and not by running a library.

## Shared shapes

**Message**: an object with `to`, `cc`, `bcc` (always lists), `from`, `replyTo`, `subject`, `text`, `html`, `headers` (an object), `attachments`, `idempotencyKey`. A field that is absent was not given. An address is a text or `{"name", "address"}`. An attachment is `{"filename", "contentType", "contentId", "content"}`, of which `contentType` and `contentId` can be absent; without a type it is `application/octet-stream`. Its `content` is one of:

- `{"text": "..."}`: this text, as UTF-8
- `{"base64": "..."}`: these bytes
- `{"size": n}`: `n` zero bytes

**Account**: the fields of an account as an application gives them, with `provider`, `apiKey`, `secretKey`, `from`, `senders`, `baseUrl`, `domain`, `region`; for SMTP `username`, `password`, `host`, `port`.

**State**: the stored document of an account, `{"v": 1, "q": [[slot, messages, recipients]], "d": [[day, messages, recipients]], "blockedUntil", "blockedReason", "failures"}`. `slot` is the number of the 15 minutes since 1970 and `day` that of the day. Both lists are in ascending order, and an entry with zero messages and zero recipients is not in them. `null` as a state means that there is no document yet; that is the same as empty lists, `0`, `""` and `0`.

**Limit**: `{"max", "per", "count"}`, always complete.

**Outcome**: `accepted`, `quota`, `throttled`, `auth`, `transient`, `deferred`, `unsuitable`, `rejected`, `unclear`.

`deferred` comes from SMTP only: a server refuses a recipient for now, and the account is fine. The reservation is released, nothing is blocked, `failures` stays, and the next account is tried. The call leaves this account out for 5 minutes, which are not stored. If nobody else can send the message, the error is `unavailable`, for which this account is free again after these 5 minutes. It is never `rejected`.

## `addresses.json`

A list of `{"input", "expect", "errorMentions"}`.

`input` is parsed as one address. `expect` is `{"name", "address"}`, with an empty name when there is none, or `null` when the input must be refused. With `errorMentions`, the text of the error must contain that word.

Parsing, for a text: if it ends with `>`, the address is what follows the last `<`, and the name is what stands before it, without ASCII spaces and tabs at both ends. Only these two are taken off, and only here: U+00A0, U+FEFF and other white space stay, and what most languages call `trim` takes too much. The check for control characters comes afterwards, so a tab inside of a name is refused. A name that begins with `"` must be one complete quoted string, in which `\x` stands for `x`. Any other name must not contain `"`, `,`, `;`, `<` or `>`: a comma may be the end of another address, whose mail would be lost. If the text does not end with `>`, all of it is the address, and nothing is trimmed. In the form `{"name", "address"}` the name is taken as it is. Control characters (Unicode category Cc) are refused everywhere else.

The domain has at least two labels of 1 to 63 letters, digits and hyphens, no hyphen at either end of a label, and a last label that is not a number. Address and domain keep their case.

## `messages.json`

A list of `{"name", "message", "valid", "recipients"}`.

`valid` tells whether the message passes the check before anything is reserved, or fails with `invalid_message`. `recipients`, if present, is the list of addresses that get it: `to`, `cc`, `bcc` in this order without repetitions.

Limits that the contract leaves open: a file name has 1 to 255 bytes in UTF-8. A content type has at most 255 characters, is `type/subtype` with optional parameters, and is neither `multipart/...` nor `message/...`, which may not be sent as base64. A content ID has 1 to 255 visible ASCII characters without `"`, `<` and `>`. 25 MB are 25 000 000 bytes.

There are no cases for values of a wrong type, which some languages cannot even write. Where it is possible to pass them, a field with a wrong type or with null is `invalid_message` as well, also in an attachment.

## `mime.json`

A list of `{"name", "id", "now", "message", "expect"}`.

`message` always has a `from`. `id` is the ID of the message and `now` its date. `expect` is the complete message, which is ASCII, with `\r\n` as line ends. Compare it byte for byte.

- Header fields in this order: `Date`, `Message-ID`, `From`, `Reply-To`, `To`, `Cc`, `Subject`, the fields of `headers` in their order, `MIME-Version`, then those of the content. Never `Bcc`.
- `Message-ID` is `<id@domain>` with the domain of `from` as it was given.
- One mailbox per line; the next begins on a new line after one space. A name is a quoted string with `\` in front of `"` and `\`. It is encoded instead if it is not printable ASCII, contains `=?`, begins or ends with a space, or has more than 60 characters; then the address follows on a new line.
- An encoded text is a list of `=?UTF-8?B?...?=`, one per line. Each holds as many whole characters as fit in 39 bytes of UTF-8. The subject is encoded under the same conditions as a name, except for the length.
- Other texts are folded in front of a space when a line would have more than 76 characters. The space stays, at the begin of the new line. There is no break before the first word.
- Text and HTML get CRLF line ends before they are encoded. Every body is base64 in lines of 76 characters.
- The boundary of a multipart is its kind and the ID: `mixed-<id>`, `related-<id>`, `alternative-<id>`. A body in base64 has no hyphen, so it cannot contain one. Files with a content ID are in `related`, the others in `mixed`.
- A file name in ASCII is a quoted string. Any other is `filename*=UTF-8''` and the name with everything but letters, digits, `-`, `.` and `_` percent-encoded, with upper case hex digits.

## `requests.json`

A list of `{"name", "account", "id", "now", "message", "expect"}`. The request that sends the message through this account. `id` is the ID of the message.

`expect` is `{"unsuitable": true}` when this vendor cannot take the message and no request may be made. Otherwise it has `method`, `url`, `headers` and one of:

- `json`: the body as a JSON value. Compare values, not bytes; the order of fields does not matter.
- `multipart`: the parts of a `multipart/form-data` body in their order, each `{"name", "filename", "contentType", "value"}`. The boundary is free.

`headers` has lower-case names and holds everything except `user-agent`, `host`, `content-length`, `connection` and, for `multipart`, `content-type`. A `user-agent` must be sent, because Resend refuses requests without one.

In JSON a value has no line ends of MIME: `Reply-To` for SMTP2GO is the value of the header field with every CRLF taken out, and the space behind it stays.

The number of recipients and the total size are not checked here. The core skips an account as `unsuitable` when the message has more recipients than the vendor takes (`mailersend` 10, others 50), or when its texts and files (raw bytes) are larger than: `gmail` 35 882 577, `resend` 40 000 000, `brevo` 20 000 000, `mailjet` 15 000 000, `smtp2go` 50 000 000, `mailersend` 25 000 000, `postmark` 10 000 000, `mailgun` 25 000 000, `sendgrid` 30 000 000.

What else makes a message `unsuitable` for a vendor, before any request. Extensions and header names count in any case:

- `brevo`: a name in `from`, `to`, `cc` or `replyTo` of more than 70 characters; any file with a content ID; a header `sender.ip` or `idempotencyKey`; a file whose name does not end with one of `.xlsx .xls .ods .docx .docm .doc .csv .pdf .txt .gif .jpg .jpeg .png .tif .tiff .rtf .bmp .cgm .css .shtml .html .htm .zip .xml .ppt .pptx .tar .ez .ics .mobi .msg .pub .eps .odt .mp3 .m4a .m4v .wma .ogg .flac .wav .aif .aifc .aiff .mp4 .mov .avi .mkv .mpeg .mpg .wmv .pkpass .xlsm`
- `mailersend`: an empty subject
- `postmark`: a subject of more than 2000 characters; a `text` or an `html` of more than 5 000 000 bytes in UTF-8, each for itself
- `sendgrid`: an empty subject; neither a `text` nor an `html` that is not empty; a header `x-sg-id` or `x-sg-eid`; an empty file; a file name with `;` or `,`

Characters are Unicode code points. The names of hidden recipients are given to no vendor.

## `answers.json`

A list of `{"name", "source", "provider", "recipients", "status", "headers", "body", "expect"}`. What the answer to such a request means.

`recipients` are the addresses that the request had. `headers` has lower-case names. `body` is the text of the body, or `null` when it broke off or was longer than 256 KiB: then only the status counts.

`expect` is `{"outcome", "messageId", "retryAfter", "rejected"}`. `messageId` is always a text; Mailjet writes a number of 64 bits, of which no digit may be lost. `retryAfter` is in seconds. It is read for every refusal, but the core uses it only for `quota` and `throttled`; `0` and a date are no value, and more than 86 400 is 86 400. `rejected` lists those of `recipients` that an accepted message does not go to.

For every vendor, a 5xx other than 503 is `unclear`, whatever its body says, unless the body names recipients to whom the message was sent.

### All rules

A port can pass every case with a list that is too short, so here is all of it. The first rule that fits counts. Texts are searched as they are written here; "in any case" is said where it is so.

**By status**, for a body that is `null` and for everything that the rules of a vendor leave open: 401 and 403 `auth`; 429 `throttled`; 408, 503 and 3xx `transient`; any other 4xx `unsuitable`; the rest `unclear`. A success status whose body lacks what is asked for below is `unclear`.

**`resend`**: 200 with `id`. Otherwise by status and `name`:

| Status and `name` | Outcome |
|---|---|
| 429 `daily_quota_exceeded`, `monthly_quota_exceeded` | `quota` |
| 429 `rate_limit_exceeded` | `throttled` |
| 400 `validation_error` | `auth` if `message` contains `API key is invalid`, else `rejected` |
| 401 `validation_error`; 401 and 403 `missing_api_key`, `restricted_api_key`, `suspended_api_key`, `invalid_permission` | `auth` |
| 403 `validation_error`, 422 `invalid_attachment` | `unsuitable` |
| 409 `concurrent_idempotent_requests` | `transient` |
| 409 `invalid_idempotent_request` | `unclear` |
| 400 `invalid_idempotency_key`; 422 `validation_error`, `invalid_parameter`, `missing_required_field`, `missing_required_parameter` | `rejected` |

**`brevo`**: 201 with `messageId`, without white space and `<`, `>` around it. 429 is `throttled`, with `x-sib-ratelimit-reset` before `retry-after`. Other 4xx by `code`, and by status without one:

| `code` | Outcome |
|---|---|
| `unauthorized`, `api-key not found`, `Authentication failed`, `permission_denied`, `account_under_validation` | `auth` |
| `not_enough_credits`, `Insufficient credits` | `quota` |
| `duplicate_request` | `throttled` |
| `Request already processed` | `unclear` |
| `invalid_parameter`, `missing_parameter`, `out_of_range`, `bad_request` | `unsuitable` if `message` contains `sender` in any case, else `rejected` |
| any other | `unsuitable` |

**`mailjet`**: every entry of `Messages` is read, whatever the status. The entries with `Status` `success` name in `To`, `Cc` and `Bcc` who gets the message (`Email`, compared in any case), and the first `MessageID` among them is the ID. If all entries are successes and the status is 200, it is accepted for everybody and needs an ID. If only some are, or the status is another, those of the recipients that are not named are in `rejected`; if none of them is named, it is `unclear`. Without a success: 429 is `throttled`. Then, for 200 and 4xx, the errors count: those in `Errors` of each entry, then the one at the top of the body, each with an `ErrorCode`. The first that is not `rejected` decides, else the first.

| `ErrorCode` | Outcome |
|---|---|
| `mj-0001`, `mj-0015` | `auth` |
| `send-0006`, `send-0007`, `send-0008` | `unsuitable` |
| `mj-0002`, `mj-0003`, `mj-0004`, `mj-0005`, `mj-0007`, `mj-0012`, `mj-0013`, `send-0003`, `send-0004`, `send-0010`, `send-0012`, `send-0016` | `rejected` |
| any other | `auth` for 401 and 403, else `unsuitable` |

**`smtp2go`**: the fields are in `data`, or at the top if there is no object `data`. A 200 needs whole numbers in `succeeded` and `failed`. "Failed" means that `failed` is above 0 or that `failures` has an entry. `succeeded` above 0 and not failed is accepted, with `email_id` if there is one. `succeeded` 0 and failed is a refusal, by the text of `failures` as JSON. Every other combination is `unclear`. 401 and 429 go by status. Other 4xx by `error_code`, without `E_ApiResponseCodes.` in it: `ENDPOINT_PERMISSION_DENIED` is `auth`, `NON_VALIDATING_IN_PAYLOAD` is `rejected`, any other goes by the text in `error`, and none by status. The texts, in any case and in this order:

| Text contains | Outcome |
|---|---|
| `monthly email allowance`, `allowance is exhausted` | `quota` |
| `exceeded the allowed sending`, `rate limit`, `ratelimit`, `too many` | `throttled` |
| `relay access denied`, `not allowed to send`, `ip allow list` | `auth` |
| `not verified`, `allowed list`, `banned list`, `allow list` | `unsuitable` |
| `unroutable domain`, `asked not to receive` | `rejected` for one recipient, `unsuitable` for several |
| anything else | `unsuitable` |

**`mailersend`**: a 202 with a warning of the `type` `ALL_SUPPRESSED` is `rejected`. Any other 202 needs the header `x-message-id`; the `recipients` of warnings `SOME_SUPPRESSED` (`email`, compared in any case) are in `rejected`. Otherwise all texts in the lists of `errors` count, or `message` if there are none and it contains `MS4`. The code of a text is the first `MS4` with the digits behind it. The first text that is not `rejected` decides, else the first. Without a text, 421 is `transient`, and the rest goes by status.

| Code | Outcome |
|---|---|
| `MS42903` | `throttled` |
| `MS42901`, `MS42204`, `MS42222`, `MS42242` | `quota` |
| `MS40301` to `MS40305` | `auth` |
| `MS42201`, `MS42202`, `MS42208`, `MS42209`, `MS42211`, `MS42215`, `MS42227`, `MS42228` | `rejected` |
| any other | `unsuitable` |

**`postmark`**: 200 with `ErrorCode` 0 and `MessageID`. If `Message` contains `inactive addresses`, the recipients that it names are in `rejected`, and it is `unclear` if it names none of them. A text names an address if one of its words is the address in any case; words end at white space and `, : ; < > ( ) ' "`, and dots at their end do not count. 413, 415 and 429 go by status. Otherwise by `ErrorCode`, whatever the status:

| `ErrorCode` | Outcome |
|---|---|
| 10, 422, 1480 | `auth` |
| 100 | `transient` |
| 406 | `rejected` if there is one recipient or `Message` names all, else `unsuitable` |
| 300, 402, 403, 410 | `rejected` |
| 411, 412, 413, 1235, 1236 | `unsuitable` |
| any other | by status |

**`mailgun`**: 200 with `id`, without white space and `<`, `>` around it. The text is `message` if that is a text, else the whole body.

| Status | Outcome |
|---|---|
| 420, 429 | `throttled` |
| 400, 403 with `authorized recipients` or `not allowed to send` in the text | `unsuitable` |
| 401, 403 | `auth` |
| 400 with a `message` | `rejected`, but `unsuitable` if it contains `'to' parameter is not a valid address` and there are several recipients |
| 404 with a `message` | `unsuitable` |
| any other | by status |

**`sendgrid`**: 202 with the header `x-message-id`. Otherwise the text is every `message` in `errors`, joined with `; `. Without a text it goes by status.

| Status | Outcome |
|---|---|
| 400, 406 | `rejected` |
| 401 | `quota` if the text contains `maximum credits exceeded` in any case, else `auth` |
| 403 | `unsuitable` if it contains `verified sender identity`, `throttled` if `temporar` or `too many bad requests`, each in any case, else `auth` |
| 413, 451 | `unsuitable` |
| 429 | `throttled` |
| any other | by status |

## `probes.json`

`{"requests": [...], "answers": [...]}`: how `verify()` checks the credentials of an HTTP account without sending.

- `requests`: `{"name", "account", "expect"}`, with `expect` as in `requests.json`. Without `json` there is no body.
- `answers`: `{"name", "provider", "status", "headers", "body", "expect": {"ok"}}`.

## `smtp.json`

A list of `{"name", "source", "provider", "stage", "code", "enhanced", "text", "expect"}`. The outcome of one refusal of an SMTP server, for the providers `gmail` and `smtp`.

`stage` is `connection` (greeting, EHLO, STARTTLS), `auth`, `message` (MAIL, DATA, the reply after the final dot) or `recipient` (RCPT). `enhanced` is the enhanced status code or empty, and `text` the rest of the reply. A text counts for `gmail` only.

The rules, of which the first that fits counts:

1. A recipient with the enhanced code `5.5.3`, or with 552 and no enhanced code: `unsuitable`. That is RFC 5321 for "too many recipients".
2. For `gmail`, the table below.
3. 525, 530, 534, 535, 538: `auth`, at every stage.
4. Below 500: `throttled` for the enhanced codes `4.3.2`, `4.4.5`, `4.7.28`, for 432, and for 454 at the stage `message`. Otherwise `deferred` for a recipient, except 421, and `transient` for everything else.
5. The stage `connection`: `transient`. The stage `auth`: `auth`.
6. The enhanced code `5.4.5`: `quota`.
7. A recipient: `unsuitable` for the enhanced codes `5.7.x`, `5.1.7` and `5.1.8`, which are about the sender, else `rejected`.
8. `unsuitable`.

Gmail, by code and enhanced code. Its texts are compared in their case, and each has to be within one line of the reply:

| Reply | Outcome |
|---|---|
| 450 4.2.1, 454 4.7.0 | `throttled` |
| 550 5.7.1 | `quota` if the text contains `Daily SMTP relay` or `has been rate limited`; else `unsuitable` if it contains `relay`, `IP you're using` or `IPv6`; else `rejected` |
| 550 5.7.0 | `auth` if the text contains `suspended`, else `unsuitable` |
| 552 5.7.0, 554 5.6.0 | `rejected` |
| 552 5.3.4 | `unsuitable` |
| 501, 502, 503, 504, 523, 555 with any other enhanced code | `unsuitable` |

## `replies.json`

A list of `{"name", "lines", "expect"}`. How the lines of one SMTP reply become `{"code", "enhanced", "text"}`, or `null` when this is not SMTP. The lines are without their ends, which are CRLF or LF alone.

- Each line is three digits, 200 to 599, and then nothing, a space or a hyphen, and the text. A hyphen says that another line follows. All lines have the same code.
- An enhanced code is at the very begin of the text of a line: three numbers with dots, the second and third of 1 to 3 digits, and then a space or the end. Its first number is the first digit of the code; if it is not, it is text.
- The first enhanced code of the reply counts. It is taken out of every line that has one, with the spaces behind it.
- The texts are joined with LF, and white space at both ends goes. The bytes are UTF-8, and what is not becomes U+FFFD.

A line of more than 4096 bytes or a reply of more than 64 KiB is not SMTP either. What is not SMTP is `transient` before the final dot and `unclear` after it. So is a reply below 400 that does not belong where it comes.

When writing the content fails, a complete reply that has already arrived counts, and without one it is `transient`.

## `recipients.json`

A list of `{"name", "provider", "replies", "expect"}`. `replies` are the replies to RCPT, one for each recipient in their order; some are never asked for.

`expect` is `{"outcome", "asked", "by", "refused"}`. `asked` is how many RCPT were sent. If `outcome` is `null`, the message goes on to DATA for those that were taken, and `refused` has the positions (from 0) of those that are in `rejected` of the result. Otherwise nobody gets the message: RSET, QUIT, and the attempt has this outcome with the reason of the reply at position `by`.

1. A reply that is `quota`, `auth`, `throttled` or `transient`, or that means too many recipients (rule 1 of `smtp.json`), ends it at once with its outcome. The last one is about the message: the recipients behind it are good, and another account can take all.
2. Otherwise all are asked. If somebody was taken and nobody is `deferred`, the message goes on. If somebody was taken and one is `deferred`, that is the outcome.
3. If nobody was taken, the outcome is `unsuitable` if any reply was that, else `deferred` if any was that, else `rejected`. The first reply with this outcome gives the reason.

## `masking.json`

A list of `{"name", "account", "text", "expect"}`. What becomes of the text of a vendor or a server before it is in a result, an error, an event or the store. In this order:

1. Every secret of the account becomes `***`, wherever it is and with ASCII letters in any case. The longest is replaced first. The secrets of an HTTP account are `apiKey`, `secretKey`, and in base64 `<apiKey>:<secretKey>` (with nothing in place of a missing one) and `api:<apiKey>`. Those of an SMTP account are the password as it was given and as it is used, and in base64 the password and `\0<username>\0<password>`.
2. The text is split into words at white space and at `< > ( ) [ ] { } " ' , ; : |`. A word with `@` or `%40` in it becomes `<address>`. Then `<<address>>` becomes `<address>`.
3. Each run of white space and control characters becomes one space, and there is none at both ends.
4. Only the first 300 characters (code points) stay.

The text of an error of the store goes the same way, with the secrets of all accounts. The error object of a database driver is not passed on: it can hold the statement with its values, and those hold recipients.

## `quota.json`

`{"reserve": [...], "release": [...], "usage": [...], "blocks": [...], "failures": [...]}`.

- `reserve`: `{"name", "limits", "state", "now", "recipients", "expect"}`. One message to that many recipients. `expect.result` is
  - `reserved`, with the new document in `expect.state`
  - `limit`, with the first moment at which it would fit in all limits in `expect.retryAt`
  - `blocked`, with the end of the block in `expect.retryAt`
  - `unsuitable`, when it needs more than the whole of a limit

  Nothing is written unless it is `reserved`. The order of the checks is: `unsuitable`, `blocked`, `limit`.
- `release`: `{"name", "state", "now", "reservedAt", "recipients", "expect": {"state"}}`. Takes a reservation of the moment `reservedAt` back.
- `usage`: `{"name", "limits", "state", "now", "expect"}`, with one `{"used", "remaining", "resetsAt"}` per limit.
- `blocks`: `{"outcome", "failures", "retryAfter", "expect"}`. For how many milliseconds an account is left alone after its `failures`th failure in a row. `retryAfter` is in seconds or `null`.
- `failures`: `{"name", "state", "now", "reservedAt", "recipients", "outcome", "retryAfter", "reason", "expect": {"state", "isQuota"}}`. The document after an outcome that blocks, written in one step at `now`. `reason` has already been masked.
  - The reservation is released as in `release`.
  - `failures` goes up by 1, for `quota`, `throttled`, `auth` and `transient` alike. The length of the block is that of `blocks` for the new number. An acceptance sets it back to 0; `deferred`, `unsuitable`, `rejected` and `unclear` leave it.
  - `blockedReason` is `<outcome>: <reason>`, or only `<outcome>` without a reason. A stored block that ends later stays, with its reason.
  - `isQuota`: whether the stored block counts as a limit that is reached, which decides between `quota_exhausted` and `unavailable`. It does if `blockedReason` begins with `quota`.

An entry counts in a window until it leaves it. That one rule gives `used`, `retryAt` and `resetsAt`, also for entries of the future after a clock went back:

| `per` | List | An entry leaves |
|---|---|---|
| `hour` | `q` | at the end of its hour |
| `day` | `q` | at the end of its day |
| `month` | `d` | at the end of its month |
| `24h` | `q` | at the begin of slot + 97 |
| `31d` | `d` | at the begin of day + 32 |

Every new document leaves out entries older than slot - 96 and day - 31 of `now`.

## `strategy.json`

A list of `{"name", "strategy", "now", "accounts", "expect"}`. Each account is `{"name", "weight", "limits", "state"}`. `expect` is the names in the order in which the accounts are tried.
