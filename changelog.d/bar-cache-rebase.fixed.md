- The daily price cache drops its older bars when a fresh fetch shows the
  history was restated for a split or bonus, so the Action columns never mix
  closes from before and after one; bars cached by earlier releases are
  dropped once and refetched.
