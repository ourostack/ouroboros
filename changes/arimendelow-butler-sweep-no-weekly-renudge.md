The Butler's daily house-care sweep now tells the owner about each problem once. Before, the same unchanged list of stuck downloads and missing movies came back every week, because a finding the owner had heard about counted as "told" for only 7 days. A finding now comes back only when it changes, or when it has been gone for 7 days in a row and then returns.

A download stalled for over a week now gets the Butler's blocklist-and-search-again fix (`media_blocklist_stalled`) on each sweep, for movies as well as shows. It never forces a removal: the tool keeps any download it can't confirm dead. If the download is still stuck, the owner is not told about it again.

A show with episodes missing for over 180 days is still reported once, and that one message now offers to stop monitoring those episodes. Movies have no such offer, because the Butler has no tool to stop monitoring a movie.
