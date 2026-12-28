package reproit

import (
	"io"
	"log"
)

// discardLog keeps the panics that the server prints out of the test output.
func discardLog() *log.Logger { return log.New(io.Discard, "", 0) }
