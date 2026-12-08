### Fixed

- **A `siblings` format that asks is told which book it is asked about**
  (#242). Before, the host's question (op 1 `sniff` with `claimed`) carried
  an empty `text`, so a format whose root 3 is the book's folder could not
  tell which file was being opened and had to pass every book on. Now
  `text` names the opened file within the folder, as in the open.
